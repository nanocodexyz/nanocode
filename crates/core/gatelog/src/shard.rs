use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::num::NonZeroU64;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use SqlParam::{Bytes, Int, Text};
use nanocode_durability_core::{
    Migration, Schema, Settle, Sql, SqlAccess, SqlDialect, SqlParam, SqlQuery, SqlSink, StoreError,
    StoreFuture, migrate_format,
};
use nanocode_platform::{MaybeSend, MaybeSync};
use nanocode_sync::{Atom, Notify, OrdMap, OrdSet, Vector};

use crate::dictionary::{self, Dictionary, LEVEL_MAX, Level};
use crate::formats::SHARD_FAMILY;
use crate::sim::{self, Mutation};
use crate::sql::{Rows, invalid, present, q, rows_of, seq_json_list, signed, unsigned};
use crate::sqlite::{SnapshotKeys, SnapshotSql, blob, int, snapshot_row, statements as sql_stmts};
use crate::store::{
    ChunkKey, ChunkSink, GateError, GateStore, Head, LiveSink, Session, SnapshotRows, SnapshotSink,
    Tip, check, snapshot_key, snapshot_rows_range,
};
use crate::wire::{
    Encoded, GateChunks, HASH_BYTES, Hash, Kind, UnwrappedGate, pack_chunks, put_var,
    rewrap_chunks, rewrap_compressed_gate, take_var, unpack_chunks, unwrap_chunks,
    unwrap_compressed_gate, var_len,
};

macro_rules! shard_table {
    ($create:literal, $n:literal) => {
        concat!(
            $create,
            " mws_shard_",
            $n,
            " (id INTEGER PRIMARY KEY, body BLOB NOT NULL, dir TEXT NOT NULL, tips BLOB)"
        )
    };
}

macro_rules! spill_table {
    ($create:literal, $n:literal) => {
        concat!($create, " mws_shard_spill_", $n, " (row INTEGER NOT NULL, session INTEGER NOT NULL, piece INTEGER NOT NULL, body BLOB NOT NULL, PRIMARY KEY (row, session, piece)) WITHOUT ROWID")
    };
}

const SCHEMA_V1: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS mws_shard (id INTEGER PRIMARY KEY, body BLOB NOT NULL, dir TEXT NOT NULL, tips BLOB)",
    "CREATE TABLE IF NOT EXISTS mws_shard_session (session INTEGER PRIMARY KEY, id TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS mws_shard_spill (row INTEGER NOT NULL, session INTEGER NOT NULL, piece INTEGER NOT NULL, body BLOB NOT NULL, PRIMARY KEY (row, session, piece)) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS mws_template (digest BLOB PRIMARY KEY, body BLOB NOT NULL) WITHOUT ROWID",
];

const SCHEMA: &[&str] = &[
    "DROP TABLE IF EXISTS mws_shard",
    "DROP TABLE IF EXISTS mws_shard_spill",
    "CREATE TABLE IF NOT EXISTS mws_shard_segment (seg INTEGER PRIMARY KEY, first INTEGER NOT NULL, opened INTEGER NOT NULL, state INTEGER NOT NULL)",
    "CREATE TABLE IF NOT EXISTS mws_shard_pack (first INTEGER PRIMARY KEY, last INTEGER NOT NULL, seg INTEGER NOT NULL, name TEXT NOT NULL, at INTEGER NOT NULL, length INTEGER NOT NULL)",
    shard_table!("CREATE TABLE IF NOT EXISTS", "1"),
    spill_table!("CREATE TABLE IF NOT EXISTS", "1"),
];

const MIGRATIONS: [Migration; 2] = [
    Migration {
        statements: [SCHEMA_V1, &[]],
        adopt: None,
    },
    Migration {
        statements: [SCHEMA, &[]],
        adopt: None,
    },
];

macro_rules! walk {
    ($n:literal) => {
        concat!("WITH RECURSIVE w(id) AS (SELECT CAST(?2 AS INTEGER) UNION ALL SELECT json_extract(s.dir, ?1 || '[0]') FROM w JOIN mws_shard_", $n, " s ON s.id = w.id WHERE json_extract(s.dir, ?1 || '[1]') > CAST(?3 AS INTEGER)) ")
    };
}

macro_rules! table {
    ($n:literal, $oo:literal, $oc:literal, $io:literal, $ic:literal) => {
        Table {
            chunked: concat!(walk!($n), "SELECT CAST(json_extract(s.dir, ?1 || '[1]') AS TEXT), ", $oo, "substr(s.body, json_extract(s.dir, ?1 || '[6]'), json_extract(s.dir, ?1 || '[7]'))", $oc, " FROM mws_shard_", $n, " s WHERE s.id IN (SELECT id FROM w) AND json_extract(s.dir, ?1 || '[6]') > 0 AND json_extract(s.dir, ?1 || '[1]') IN (SELECT value FROM json_each(?4)) ORDER BY s.id"),
            clear_shard: concat!("DELETE FROM mws_shard_", $n),
            clear_spill: concat!("DELETE FROM mws_shard_spill_", $n),
            create_shard: shard_table!("CREATE TABLE", $n),
            create_spill: spill_table!("CREATE TABLE", $n),
            drop_shard: concat!("DROP TABLE mws_shard_", $n),
            drop_spill: concat!("DROP TABLE mws_shard_spill_", $n),
            flush: concat!("INSERT INTO mws_shard_", $n, " (id, body, dir, tips) VALUES (CAST(?1 AS INTEGER), ", $io, "?2", $ic, ", ?3, nullif(", $io, "?4", $ic, ", x''))"),
            frames: concat!("SELECT CAST(s.id AS TEXT), j.key, CAST(json_extract(j.value, '$[1]') AS TEXT), CAST(json_extract(j.value, '$[2]') AS TEXT), CAST(json_extract(j.value, '$[3]') AS TEXT) FROM mws_shard_", $n, " s, json_each(s.dir) j WHERE s.id > (SELECT coalesce(max(id), 0) FROM mws_shard_", $n, ") - CAST(?1 AS INTEGER) ORDER BY s.id"),
            indexed: concat!("SELECT ", $oo, "substr(s.body, json_extract(j.value, '$[1]'), json_extract(j.value, '$[2]'))", $oc, " FROM json_each(?1) j JOIN mws_shard_", $n, " s ON s.id = json_extract(j.value, '$[0]') ORDER BY j.key"),
            last: concat!("SELECT CAST(coalesce(max(id), 0) AS TEXT) FROM mws_shard_", $n),
            live: concat!(walk!($n), "SELECT CAST(json_extract(s.dir, ?1 || '[1]') AS TEXT), ", $oo, "substr(s.body, json_extract(s.dir, ?1 || '[4]'), json_extract(s.dir, ?1 || '[5]'))", $oc, ", CAST(s.id AS TEXT), CAST(json_extract(s.dir, ?1 || '[4]') AS TEXT), CAST(json_extract(s.dir, ?1 || '[5]') AS TEXT), CAST(json_extract(s.dir, ?1 || '[0]') AS TEXT) FROM mws_shard_", $n, " s WHERE s.id IN (SELECT id FROM w) ORDER BY s.id"),
            bound: concat!("WITH c AS (SELECT s.id AS id, sum(length(s.body) + coalesce((SELECT sum(length(p.body)) FROM mws_shard_spill_", $n, " p WHERE p.row = s.id), 0)) OVER (ORDER BY s.id) AS run FROM mws_shard_", $n, " s WHERE s.id > CAST(?1 AS INTEGER)) SELECT CAST(id AS TEXT) FROM c WHERE run >= CAST(?2 AS INTEGER) OR id = (SELECT max(id) FROM c) ORDER BY id LIMIT 1"),
            packed: concat!("SELECT j.key, CAST(json_extract(j.value, '$[1]') AS TEXT), CAST(json_extract(j.value, '$[0]') AS TEXT), CAST(s.id AS TEXT), ", $oo, "substr(s.body, json_extract(j.value, '$[4]'), json_extract(j.value, '$[5]'))", $oc, ", ", $oo, "substr(s.body, json_extract(j.value, '$[6]'), json_extract(j.value, '$[7]'))", $oc, ", CAST(json_extract(j.value, '$[6]') AS TEXT), CAST(json_extract(j.value, '$[7]') AS TEXT) FROM mws_shard_", $n, " s, json_each(s.dir) j WHERE s.id > CAST(?1 AS INTEGER) AND s.id <= CAST(?2 AS INTEGER) ORDER BY s.id"),
            pieces: concat!("SELECT CAST(row AS TEXT), CAST(session AS TEXT), ", $oo, "body", $oc, " FROM mws_shard_spill_", $n, " WHERE row > CAST(?1 AS INTEGER) AND row <= CAST(?2 AS INTEGER) ORDER BY session, row, piece"),
            spill: concat!("INSERT INTO mws_shard_spill_", $n, " (row, session, piece, body) VALUES (CAST(?1 AS INTEGER), CAST(?2 AS INTEGER), CAST(?3 AS INTEGER), ", $io, "?4", $ic, ")"),
            spilled: concat!(walk!($n), "SELECT CAST(json_extract(s.dir, ?1 || '[1]') AS TEXT), ", $oo, "p.body", $oc, " FROM mws_shard_", $n, " s JOIN mws_shard_spill_", $n, " p ON p.row = s.id AND p.session = CAST(?5 AS INTEGER) WHERE s.id IN (SELECT id FROM w) AND json_extract(s.dir, ?1 || '[6]') = 0 AND json_extract(s.dir, ?1 || '[1]') IN (SELECT value FROM json_each(?4)) ORDER BY s.id, p.piece"),
            steps: concat!(walk!($n), "SELECT CAST(json_extract(s.dir, ?1 || '[1]') AS TEXT), CAST(json_extract(s.dir, ?1 || '[0]') AS TEXT) FROM mws_shard_", $n, " s WHERE s.id IN (SELECT id FROM w) ORDER BY s.id LIMIT 1"),
            tips: concat!("SELECT CAST(id AS TEXT), ", $oo, "tips", $oc, " FROM mws_shard_", $n, " WHERE id > (SELECT coalesce(max(id), 0) FROM mws_shard_", $n, ") - CAST(?1 AS INTEGER) AND tips IS NOT NULL ORDER BY id DESC LIMIT 1"),
        }
    };
}

const ENROL: &str = "INSERT INTO mws_shard_session (session, id) VALUES (CAST(?1 AS INTEGER), ?2) ON CONFLICT (session) DO NOTHING";
const SESSION: &str = "SELECT id FROM mws_shard_session WHERE session = CAST(?1 AS INTEGER)";
const SEGMENTS: &str = "SELECT CAST(seg AS TEXT), CAST(first AS TEXT), CAST(state AS TEXT) FROM mws_shard_segment ORDER BY seg";
const FIRST_SEGMENT: &str = "INSERT INTO mws_shard_segment (seg, first, opened, state) VALUES (1, 1, CAST(?1 AS INTEGER), 0) ON CONFLICT (seg) DO NOTHING";
const OPEN_SEGMENT: &str = "INSERT INTO mws_shard_segment (seg, first, opened, state) VALUES (CAST(?1 AS INTEGER), CAST(?2 AS INTEGER), CAST(?3 AS INTEGER), 0)";
const PACKED: &str =
    "UPDATE mws_shard_segment SET state = 1 WHERE seg = CAST(?1 AS INTEGER) AND state = 0";
const EXPIRED: &str = "UPDATE mws_shard_segment SET state = 2 WHERE seg = CAST(?1 AS INTEGER)";
const PUT_PACK: &str = "INSERT INTO mws_shard_pack (first, last, seg, name, at, length) VALUES (CAST(?1 AS INTEGER), CAST(?2 AS INTEGER), CAST(?3 AS INTEGER), ?4, CAST(?5 AS INTEGER), CAST(?6 AS INTEGER))";
const PACK: &str = "SELECT name, CAST(at AS TEXT), CAST(length AS TEXT), CAST(last AS TEXT) FROM mws_shard_pack WHERE first <= CAST(?1 AS INTEGER) ORDER BY first DESC LIMIT 1";
const PACKS: &str =
    "SELECT name FROM mws_shard_pack WHERE seg = CAST(?1 AS INTEGER) ORDER BY first";
const FORGET: &str = "DELETE FROM mws_shard_pack WHERE seg = CAST(?1 AS INTEGER)";

struct Table {
    bound: &'static str,
    chunked: &'static str,
    clear_shard: &'static str,
    clear_spill: &'static str,
    create_shard: &'static str,
    create_spill: &'static str,
    drop_shard: &'static str,
    drop_spill: &'static str,
    flush: &'static str,
    frames: &'static str,
    indexed: &'static str,
    last: &'static str,
    live: &'static str,
    packed: &'static str,
    pieces: &'static str,
    spill: &'static str,
    spilled: &'static str,
    steps: &'static str,
    tips: &'static str,
}

const HEX_TABLES: [Table; 2] = [
    table!("0", "hex(", ")", "unhex(", ")"),
    table!("1", "hex(", ")", "unhex(", ")"),
];

const RAW_TABLES: [Table; 2] = [table!("0", "", "", "", ""), table!("1", "", "", "", "")];

const EPOCH: u64 = 1;
const WORD_BYTES: usize = size_of::<u64>();
const I64_TEXT_MAX: usize = "-9223372036854775808".len();
const DIR_FIELDS: usize = 8;
const DIR_ENTRY_MAX: usize =
    I64_TEXT_MAX + "\"\":[]".len() + DIR_FIELDS * I64_TEXT_MAX + (DIR_FIELDS - 1) + ",".len();
const ROW_FIXED_MAX: usize = I64_TEXT_MAX + "{}".len();

const PACK_SLICE_MAGIC: [u8; 5] = [0x00, b'N', b'C', b'P', 1];
const PACK_GROUP_MAGIC: [u8; 5] = [0x00, b'N', b'C', b'B', 1];
const PACK_GATE_RAW: u8 = 0;
const PACK_GATE_UNWRAPPED: u8 = 1;
const PACK_CHUNKS_EMPTY: u8 = 0;
const PACK_CHUNKS_RAW: u8 = 1;
const PACK_CHUNKS_UNWRAPPED: u8 = 2;
const PACK_GROUP_SLICE_MAX: usize = 8 * 1024;
const PACK_GROUP_BLOCK_MAX: usize = 128 * 1024;
const PACK_MUTATION_NONE: u8 = 0;
const PACK_MUTATION_SKIP_COMPRESS: u8 = 1;
const PACK_MUTATION_CORRUPT_GATE: u8 = 2;
const PACK_MUTATION_LIVE_AFTER_IGNORES_FLOOR: u8 = 3;
const PACK_MUTATION_SNAPSHOT_DROPPED: u8 = 4;

static PACK_MUTATION: AtomicU8 = AtomicU8::new(PACK_MUTATION_NONE);

fn pack_mutated(code: u8) -> bool {
    PACK_MUTATION.load(Ordering::Relaxed) == code
}

pub trait PackStore: MaybeSend + MaybeSync {
    fn put<'a>(&'a self, name: &'a str, bytes: &'a [u8])
    -> StoreFuture<'a, Result<(), StoreError>>;
    fn get<'a>(
        &'a self,
        name: &'a str,
        at: u64,
        length: u64,
    ) -> StoreFuture<'a, Result<Vec<u8>, StoreError>>;
    fn delete<'a>(&'a self, name: &'a str) -> StoreFuture<'a, Result<(), StoreError>>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShardPolicy {
    pub tips_every: NonZeroU64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flushed {
    pub bytes: u64,
    pub frames: u64,
    pub rolled: bool,
    pub rows: u64,
    pub spilled: u64,
    pub tips: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Spilled {
    pub bytes: u64,
    pub frames: u64,
    pub packs: u64,
    pub slices: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AgentTip {
    check: u64,
    last: u64,
    root: u64,
    row: u64,
}

impl AgentTip {
    const fn head(self) -> Head {
        Head {
            epoch: EPOCH,
            last: self.last,
            root: self.root,
            deferred_base: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Live,
    Packed,
    Expired,
}

impl Stage {
    fn parse(code: i64) -> Result<Self, StoreError> {
        match code {
            0 => Ok(Self::Live),
            1 => Ok(Self::Packed),
            2 => Ok(Self::Expired),
            other => Err(invalid(format!("a shard segment has state {other}"))),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Segment {
    first: u64,
    stage: Stage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Spot {
    len: u64,
    off: u64,
    row: u64,
    seg: u64,
}

#[derive(Clone)]
struct Frame {
    check: u64,
    chunks: Arc<[u8]>,
    gate: Arc<[u8]>,
    root: u64,
    seq: u64,
    spilled: bool,
}

#[derive(Clone, Default)]
struct Warm {
    flushing: bool,
    flying: OrdSet<u64>,
    index: OrdMap<u64, Vector<Spot>>,
    last_row: u64,
    pending: OrdMap<u64, Frame>,
    segments: OrdMap<u64, Segment>,
    tips: OrdMap<u64, AgentTip>,
    tips_row: u64,
}

impl Warm {
    fn current(&self) -> Result<(u64, Segment), StoreError> {
        segment_current(&self.segments)
    }
}

#[derive(Clone)]
enum Loaded {
    Cold(u64),
    Warm(Warm),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Landed,
    Lost,
}

#[derive(Clone)]
struct State {
    batch: u64,
    generation: u64,
    layout: u64,
    loaded: Loaded,
    maintaining: bool,
    outcomes: OrdMap<u64, Outcome>,
    rolling: Option<(u64, u64)>,
    waiters: OrdMap<u64, u64>,
}

impl State {
    fn lose(&mut self) {
        let open = self.batch;
        if self.waiters.contains_key(&open) {
            self.outcomes.insert(open, Outcome::Lost);
        }
        self.batch += 1;
        self.generation += 1;
        self.layout += 1;
        self.loaded = Loaded::Cold(self.generation);
    }
}

struct Row {
    body: Vec<u8>,
    dir: String,
    id: u64,
    seg: u64,
    spills: Vec<(u64, Arc<[u8]>)>,
    tips: Vec<u8>,
}

struct Built {
    flushed: Flushed,
    last_row: u64,
    opened: Option<u64>,
    rows: Vec<Row>,
    seg: u64,
    spots: Vec<(u64, Spot, bool)>,
    tips: OrdMap<u64, AgentTip>,
    tips_row: u64,
}

struct Pack {
    at: u64,
    bytes: Vec<u8>,
    first: u64,
    last: u64,
    length: u64,
    name: String,
    slices: u64,
}

#[derive(Clone, Copy)]
struct Entry {
    first: u64,
    key: u64,
    last: u64,
    length: u64,
    offset: u64,
    prev: u64,
}

struct Slice {
    entry: Entry,
    name: String,
}

enum Hop {
    Live { seg: u64, row: u64 },
    Packed(Slice),
}

struct OwnedPackFrame {
    chunks: Vec<u8>,
    gate: Vec<u8>,
    seq: u64,
}

struct SpillFrame {
    chunks: Vec<u8>,
    gate: Vec<u8>,
    prev: u64,
    seq: u64,
}

struct PendingSlice<'a> {
    key: u64,
    first: u64,
    last: u64,
    prev: u64,
    raw_len: usize,
    inner: Vec<u8>,
    frames: &'a [SpillFrame],
}

pub struct ShardGates<H: ?Sized> {
    flushed: Notify,
    host: Arc<H>,
    packs: Arc<dyn PackStore>,
    policy: ShardPolicy,
    rows: Rows,
    state: Atom<State>,
}

impl<H: ?Sized> ShardGates<H> {
    pub const SCHEMA: Schema = Schema {
        component: SHARD_FAMILY,
        migrations: &MIGRATIONS,
    };
}

fn slice_range<'a>(
    bytes: &'a [u8],
    off: u64,
    len: u64,
    what: &str,
) -> Result<&'a [u8], StoreError> {
    let start = usize::try_from(off).map_err(|_| invalid(format!("{what} offset overflow")))?;
    let size = usize::try_from(len).map_err(|_| invalid(format!("{what} length overflow")))?;
    let end = start
        .checked_add(size)
        .ok_or_else(|| invalid(format!("{what} range overflow")))?;
    bytes
        .get(start..end)
        .ok_or_else(|| invalid(format!("{what} range lies outside pack")))
}

impl ShardGates<()> {
    pub fn set_pack_mutation(code: u8) {
        PACK_MUTATION.store(code, Ordering::SeqCst);
    }

    pub fn pack_cold_slice(
        session_key: u64,
        first: u64,
        frames: &[(u64, &[u8], &[u8])],
    ) -> Result<Vec<u8>, StoreError> {
        let spill: Vec<SpillFrame> = frames
            .iter()
            .map(|(seq, gate, chunks)| SpillFrame {
                chunks: chunks.to_vec(),
                gate: gate.to_vec(),
                prev: 0,
                seq: *seq,
            })
            .collect();
        if spill.is_empty() {
            return Err(invalid("a cold pack slice must hold at least one frame"));
        }
        if spill[0].seq != first {
            return Err(invalid(format!(
                "cold pack slice starts at {} instead of {first}",
                spill[0].seq
            )));
        }
        let raw_len = raw_slice_len(&spill);
        if !pack_mutated(PACK_MUTATION_SKIP_COMPRESS) {
            let inner = encode_session_inner(session_key, &spill)?;
            let compressed = compress_pack_payload(PACK_SLICE_MAGIC, &inner)?;
            if compressed.len() < raw_len {
                return Ok(compressed);
            }
        }
        let mut out = Vec::with_capacity(raw_len);
        write_raw_slice(&mut out, &spill);
        Ok(out)
    }

    pub fn unpack_cold_slice(
        session_key: u64,
        first: u64,
        last: u64,
        bytes: &[u8],
    ) -> Result<Vec<(u64, Vec<u8>, Vec<u8>)>, StoreError> {
        let entry = Entry {
            first,
            key: session_key,
            last,
            length: bytes.len() as u64,
            offset: 0,
            prev: 0,
        };
        Ok(decode_pack_slice(bytes, &entry)?
            .into_iter()
            .map(|f| (f.seq, f.gate, f.chunks))
            .collect())
    }

    pub fn pack_cold_segment(
        sessions: &[(u64, u64, Vec<(u64, Vec<u8>, Vec<u8>)>)],
    ) -> Result<(Vec<u8>, u64, u64), StoreError> {
        let mut map: BTreeMap<i64, Vec<SpillFrame>> = BTreeMap::new();
        for (session_key, prev, frames) in sessions {
            let list: Vec<SpillFrame> = frames
                .iter()
                .enumerate()
                .map(|(at, (seq, gate, chunks))| SpillFrame {
                    chunks: chunks.clone(),
                    gate: gate.clone(),
                    prev: if at == 0 { *prev } else { 0 },
                    seq: *seq,
                })
                .collect();
            if !list.is_empty() {
                map.insert(signed(*session_key), list);
            }
        }
        let pack = build_pack(String::new(), 1, 1, &map)?;
        Ok((pack.bytes, pack.at, pack.length))
    }

    pub fn unpack_cold_segment_slice(
        pack: &[u8],
        index_at: u64,
        index_len: u64,
        session_key: u64,
    ) -> Result<Vec<(u64, Vec<u8>, Vec<u8>)>, StoreError> {
        let index_bytes = slice_range(pack, index_at, index_len, "pack index")?;
        let entry = decode_index(index_bytes)?
            .into_iter()
            .find(|e| e.key == session_key)
            .ok_or_else(|| invalid(format!("pack holds no slice for session {session_key}")))?;
        let slice = slice_range(pack, entry.offset, entry.length, "slice")?;
        Ok(decode_pack_slice(slice, &entry)?
            .into_iter()
            .map(|f| (f.seq, f.gate, f.chunks))
            .collect())
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
    err: &'static str,
}

impl<'a> Reader<'a> {
    const fn new(bytes: &'a [u8], err: &'static str) -> Self {
        Self { bytes, at: 0, err }
    }

    fn fail(&self) -> StoreError {
        invalid(self.err)
    }

    fn u8(&mut self) -> Result<u8, StoreError> {
        let byte = *self.bytes.get(self.at).ok_or_else(|| self.fail())?;
        self.at += 1;
        Ok(byte)
    }

    fn var(&mut self) -> Result<u64, StoreError> {
        take_var(self.bytes, &mut self.at).ok_or_else(|| self.fail())
    }

    fn word(&mut self) -> Result<u64, StoreError> {
        let taken = self.slice(WORD_BYTES as u64)?;
        Ok(u64::from_le_bytes(
            taken.try_into().map_err(|_| self.fail())?,
        ))
    }

    fn slice(&mut self, len: u64) -> Result<&'a [u8], StoreError> {
        let len = usize::try_from(len).map_err(|_| self.fail())?;
        let end = self.at.checked_add(len).ok_or_else(|| self.fail())?;
        let taken = self.bytes.get(self.at..end).ok_or_else(|| self.fail())?;
        self.at = end;
        Ok(taken)
    }

    fn bytes(&mut self) -> Result<&'a [u8], StoreError> {
        let len = self.var()?;
        self.slice(len)
    }

    fn hash(&mut self) -> Result<Hash, StoreError> {
        self.slice(HASH_BYTES as u64)?
            .try_into()
            .map_err(|_| self.fail())
    }
}

fn segment_current(segments: &OrdMap<u64, Segment>) -> Result<(u64, Segment), StoreError> {
    segments
        .get_max()
        .copied()
        .ok_or_else(|| invalid("the shard holds no segment"))
}

fn segment_of(segments: &OrdMap<u64, Segment>, row: u64) -> Result<(u64, Segment), StoreError> {
    segments
        .iter()
        .rev()
        .find(|(_, seg)| seg.first <= row)
        .map(|(k, seg)| (*k, *seg))
        .ok_or_else(|| invalid(format!("no shard segment holds row {row}")))
}

fn path(key: u64) -> String {
    format!("$.\"{}\"", signed(key))
}

fn read_utf8(cols: &[Option<&[u8]>], at: usize, what: &str) -> Result<String, StoreError> {
    std::str::from_utf8(present(cols, at)?)
        .map(str::to_owned)
        .map_err(|_| invalid(format!("a {what} is not UTF-8")))
}

fn encode_tips(tips: &OrdMap<u64, AgentTip>) -> Vec<u8> {
    let mut out = Vec::new();
    put_var(&mut out, tips.len() as u64);
    for (key, tip) in tips.iter() {
        out.extend_from_slice(&key.to_le_bytes());
        put_var(&mut out, tip.last);
        put_var(&mut out, tip.root);
        put_var(&mut out, tip.row);
        out.extend_from_slice(&tip.check.to_le_bytes());
    }
    out
}

fn decode_tips(bytes: &[u8]) -> Result<OrdMap<u64, AgentTip>, StoreError> {
    let mut r = Reader::new(bytes, "a shard tips cell is truncated");
    let mut tips = OrdMap::default();
    for _ in 0..r.var()? {
        let key = r.word()?;
        tips.insert(
            key,
            AgentTip {
                last: r.var()?,
                root: r.var()?,
                row: r.var()?,
                check: r.word()?,
            },
        );
    }
    if r.at != bytes.len() {
        return Err(invalid(format!(
            "{} bytes follow a shard tips cell",
            bytes.len() - r.at
        )));
    }
    Ok(tips)
}

fn encode_index(entries: &[Entry]) -> Vec<u8> {
    let shift = u64::from(sim::mutated(Mutation::PackIndexOffByOne));
    let mut out = Vec::new();
    put_var(&mut out, entries.len() as u64);
    for e in entries {
        out.extend_from_slice(&e.key.to_le_bytes());
        put_var(&mut out, e.offset + shift);
        put_var(&mut out, e.length);
        put_var(&mut out, e.first);
        put_var(&mut out, e.last);
        put_var(&mut out, e.prev);
    }
    out
}

fn decode_index(bytes: &[u8]) -> Result<Vec<Entry>, StoreError> {
    let mut r = Reader::new(bytes, "a shard pack index is truncated");
    let mut entries = Vec::new();
    for _ in 0..r.var()? {
        entries.push(Entry {
            key: r.word()?,
            offset: r.var()?,
            length: r.var()?,
            first: r.var()?,
            last: r.var()?,
            prev: r.var()?,
        });
    }
    if r.at != bytes.len() {
        return Err(invalid(format!(
            "{} bytes follow a shard pack index",
            bytes.len() - r.at
        )));
    }
    Ok(entries)
}

fn pack_frames(bytes: &[u8], entry: &Entry) -> Result<Vec<OwnedPackFrame>, StoreError> {
    let mut r = Reader::new(bytes, "a shard pack slice is truncated");
    let (mut frames, mut expected) = (Vec::new(), entry.first);
    while r.at < bytes.len() {
        let seq = r.var()?;
        if seq != expected {
            return Err(invalid(format!(
                "a shard pack slice skips from {expected} to {seq}"
            )));
        }
        frames.push(OwnedPackFrame {
            gate: r.bytes()?.to_vec(),
            chunks: r.bytes()?.to_vec(),
            seq,
        });
        expected += 1;
    }
    if expected != entry.last + 1 {
        return Err(invalid(format!(
            "a shard pack slice ends at {} below its last {}",
            expected - 1,
            entry.last
        )));
    }
    Ok(frames)
}

fn raw_slice_len(frames: &[SpillFrame]) -> usize {
    frames
        .iter()
        .map(|f| {
            var_len(f.seq)
                + var_len(f.gate.len() as u64)
                + f.gate.len()
                + var_len(f.chunks.len() as u64)
                + f.chunks.len()
        })
        .sum()
}

fn write_raw_slice(out: &mut Vec<u8>, frames: &[SpillFrame]) {
    for f in frames {
        put_var(out, f.seq);
        put_var(out, f.gate.len() as u64);
        out.extend_from_slice(&f.gate);
        put_var(out, f.chunks.len() as u64);
        out.extend_from_slice(&f.chunks);
    }
}

fn encode_session_inner(session_key: u64, frames: &[SpillFrame]) -> Result<Vec<u8>, StoreError> {
    let Some(head) = frames.first() else {
        return Err(invalid("a cold pack slice holds no frames"));
    };
    let first_seq = head.seq;
    let mut expected = first_seq;
    let mut meta = Vec::with_capacity(frames.len() * 12);
    let (mut gate_bodies, mut chunk_bodies) = (Vec::new(), Vec::new());
    let (mut prev_epoch, mut prev_turn, mut prev_dict) = (0_u64, 0_u64, 0_u64);
    for frame in frames {
        if frame.seq != expected {
            return Err(invalid(format!(
                "a cold pack slice skips from {expected} to {}",
                frame.seq
            )));
        }
        expected += 1;
        let codec = if let Some(u) = unwrap_compressed_gate(session_key, &frame.gate)
            && u.seq == frame.seq
        {
            meta.extend([PACK_GATE_UNWRAPPED, u.version, u.flags, u.level]);
            put_var(&mut meta, u.epoch ^ prev_epoch);
            prev_epoch = u.epoch;
            put_var(&mut meta, u.turn.wrapping_sub(prev_turn));
            prev_turn = u.turn;
            put_var(&mut meta, u.dictionary ^ prev_dict);
            prev_dict = u.dictionary;
            put_var(&mut meta, u.plain.len() as u64);
            gate_bodies.extend_from_slice(&u.plain);
            Some((u.dictionary, u.level))
        } else {
            meta.push(PACK_GATE_RAW);
            put_var(&mut meta, frame.gate.len() as u64);
            gate_bodies.extend_from_slice(&frame.gate);
            None
        };
        if frame.chunks.is_empty() {
            meta.push(PACK_CHUNKS_EMPTY);
        } else if let Some((dict_id, lvl)) = codec
            && let (Some(dict), Some(level)) =
                (dictionary::shipped(dict_id), Level::new(i32::from(lvl)))
            && let Some(plain_chunks) = unwrap_chunks(&frame.chunks, dict, level)
        {
            meta.push(PACK_CHUNKS_UNWRAPPED);
            put_var(&mut meta, plain_chunks.len() as u64);
            for (digest, plain) in plain_chunks {
                meta.extend_from_slice(&digest);
                put_var(&mut meta, plain.len() as u64);
                chunk_bodies.extend_from_slice(&plain);
            }
        } else {
            meta.push(PACK_CHUNKS_RAW);
            put_var(&mut meta, frame.chunks.len() as u64);
            chunk_bodies.extend_from_slice(&frame.chunks);
        }
    }
    if pack_mutated(PACK_MUTATION_CORRUPT_GATE) && !gate_bodies.is_empty() {
        gate_bodies[0] ^= 0x01;
    }
    let mut inner = Vec::with_capacity(meta.len() + gate_bodies.len() + chunk_bodies.len() + 32);
    for v in [
        first_seq,
        frames.len() as u64,
        meta.len() as u64,
        gate_bodies.len() as u64,
        chunk_bodies.len() as u64,
    ] {
        put_var(&mut inner, v);
    }
    inner.extend_from_slice(&meta);
    inner.extend_from_slice(&gate_bodies);
    inner.extend_from_slice(&chunk_bodies);
    Ok(inner)
}

fn compress_pack_payload(magic: [u8; 5], inner: &[u8]) -> Result<Vec<u8>, StoreError> {
    let level = Level::new(LEVEL_MAX).ok_or_else(|| invalid("invalid zstd level"))?;
    let dict = Dictionary::GATELOG_V1;
    let frame = dictionary::compress(inner, dict, level).map_err(|e| invalid(e.to_string()))?;
    let mut out = Vec::with_capacity(magic.len() + 20 + frame.len());
    out.extend_from_slice(&magic);
    put_var(&mut out, dict.id());
    put_var(&mut out, inner.len() as u64);
    out.extend_from_slice(&frame);
    Ok(out)
}

fn decompress_pack_payload(bytes: &[u8]) -> Result<Vec<u8>, StoreError> {
    let mut r = Reader::new(bytes, "a compressed shard pack slice is truncated");
    r.at = PACK_SLICE_MAGIC.len();
    let (dict_id, plain_len) = (r.var()?, r.var()?);
    let dict = dictionary::shipped(dict_id)
        .ok_or_else(|| invalid(format!("a shard pack names unknown dictionary {dict_id}")))?;
    let frame = bytes.get(r.at..).ok_or_else(|| r.fail())?;
    let plain =
        dictionary::decompress(frame, dict, Some(plain_len)).map_err(|e| invalid(e.to_string()))?;
    if plain.len() as u64 != plain_len {
        return Err(invalid("a compressed shard pack slice length mismatches"));
    }
    Ok(plain)
}

fn decode_session_inner(
    session_key: u64,
    inner: &[u8],
    entry: &Entry,
) -> Result<Vec<OwnedPackFrame>, StoreError> {
    const TRUNC: &str = "a compressed shard pack session payload is truncated";
    let mut r = Reader::new(inner, TRUNC);
    let (first_seq, count, meta_len, gates_len, chunks_len) =
        (r.var()?, r.var()?, r.var()?, r.var()?, r.var()?);
    if first_seq != entry.first {
        return Err(invalid(format!(
            "a shard pack slice starts at {first_seq} instead of {}",
            entry.first
        )));
    }
    if first_seq.checked_add(count) != Some(entry.last + 1) {
        return Err(invalid(format!(
            "a shard pack slice covers {count} frames from {first_seq}, not ending at {}",
            entry.last
        )));
    }
    let mut mr = Reader::new(r.slice(meta_len)?, TRUNC);
    let mut gr = Reader::new(r.slice(gates_len)?, TRUNC);
    let mut cr = Reader::new(r.slice(chunks_len)?, TRUNC);
    if r.at != inner.len() {
        return Err(invalid(
            "trailing bytes follow a compressed shard pack slice",
        ));
    }
    let (mut prev_epoch, mut prev_turn, mut prev_dict) = (0_u64, 0_u64, 0_u64);
    let mut frames = Vec::with_capacity(usize::try_from(count).map_err(|_| invalid(TRUNC))?);
    for offset in 0..count {
        let seq = first_seq + offset;
        let (gate, codec) = match mr.u8()? {
            PACK_GATE_RAW => {
                let len = mr.var()?;
                (gr.slice(len)?.to_vec(), None)
            }
            PACK_GATE_UNWRAPPED => {
                let (version, flags, level) = (mr.u8()?, mr.u8()?, mr.u8()?);
                let epoch = prev_epoch ^ mr.var()?;
                prev_epoch = epoch;
                let turn = prev_turn.wrapping_add(mr.var()?);
                prev_turn = turn;
                let dictionary = prev_dict ^ mr.var()?;
                prev_dict = dictionary;
                let plain_len = mr.var()?;
                let plain = gr.slice(plain_len)?.to_vec();
                let unwrapped = UnwrappedGate {
                    version,
                    flags,
                    level,
                    epoch,
                    seq,
                    turn,
                    dictionary,
                    plain,
                };
                let gate = rewrap_compressed_gate(session_key, &unwrapped)
                    .map_err(|e| invalid(e.to_string()))?;
                (gate, Some((dictionary, level)))
            }
            other => {
                return Err(invalid(format!(
                    "a compressed shard pack slice has gate mode {other}"
                )));
            }
        };
        let chunks = match mr.u8()? {
            PACK_CHUNKS_EMPTY => Vec::new(),
            PACK_CHUNKS_RAW => {
                let len = mr.var()?;
                cr.slice(len)?.to_vec()
            }
            PACK_CHUNKS_UNWRAPPED => {
                let (dict_id, lvl) = codec.ok_or_else(|| {
                    invalid("unwrapped pack chunks require an unwrapped gate codec")
                })?;
                let dict = dictionary::shipped(dict_id)
                    .ok_or_else(|| invalid(format!("unknown chunk dictionary {dict_id}")))?;
                let level = Level::new(i32::from(lvl))
                    .ok_or_else(|| invalid(format!("unknown chunk zstd level {lvl}")))?;
                let n = usize::try_from(mr.var()?).map_err(|_| invalid(TRUNC))?;
                let mut rows = Vec::with_capacity(n);
                for _ in 0..n {
                    let digest = mr.hash()?;
                    let len = mr.var()?;
                    rows.push((digest, cr.slice(len)?));
                }
                rewrap_chunks(&rows, dict, level).map_err(|e| invalid(e.to_string()))?
            }
            other => {
                return Err(invalid(format!(
                    "a compressed shard pack slice has chunks mode {other}"
                )));
            }
        };
        frames.push(OwnedPackFrame { chunks, gate, seq });
    }
    if mr.at != mr.bytes.len() || gr.at != gr.bytes.len() || cr.at != cr.bytes.len() {
        return Err(invalid(
            "trailing bytes follow frames in a compressed shard pack slice",
        ));
    }
    Ok(frames)
}

fn decode_pack_slice(bytes: &[u8], entry: &Entry) -> Result<Vec<OwnedPackFrame>, StoreError> {
    if bytes.first() != Some(&0) {
        return pack_frames(bytes, entry);
    }
    if bytes.starts_with(&PACK_SLICE_MAGIC) {
        let inner = decompress_pack_payload(bytes)?;
        return decode_session_inner(entry.key, &inner, entry);
    }
    if bytes.starts_with(&PACK_GROUP_MAGIC) {
        let group = decompress_pack_payload(bytes)?;
        let mut r = Reader::new(&group, "a compressed shard pack group is truncated");
        let mut found = None;
        for _ in 0..r.var()? {
            let (key, offset, length) = (r.word()?, r.var()?, r.var()?);
            if key == entry.key {
                found = Some((offset, length));
            }
        }
        let body = group.get(r.at..).ok_or_else(|| r.fail())?;
        let (off, len) = found.ok_or_else(|| {
            invalid(format!(
                "a compressed shard pack group holds no session {}",
                entry.key
            ))
        })?;
        let inner = slice_range(body, off, len, "group slice").map_err(|_| r.fail())?;
        return decode_session_inner(entry.key, inner, entry);
    }
    Err(invalid("a shard pack slice has an unknown header"))
}

fn write_slice_entry(
    bytes: &mut Vec<u8>,
    entries: &mut BTreeMap<i64, Entry>,
    s: &PendingSlice<'_>,
) -> Result<(), StoreError> {
    let offset = bytes.len() as u64;
    let compressed = compress_pack_payload(PACK_SLICE_MAGIC, &s.inner)?;
    if compressed.len() < s.raw_len {
        bytes.extend_from_slice(&compressed);
    } else {
        write_raw_slice(bytes, s.frames);
    }
    entries.insert(
        signed(s.key),
        Entry {
            first: s.first,
            key: s.key,
            last: s.last,
            length: bytes.len() as u64 - offset,
            offset,
            prev: s.prev,
        },
    );
    Ok(())
}

fn flush_small_group(
    bytes: &mut Vec<u8>,
    group: &[PendingSlice<'_>],
    entries: &mut BTreeMap<i64, Entry>,
) -> Result<(), StoreError> {
    match group {
        [] => return Ok(()),
        [single] => return write_slice_entry(bytes, entries, single),
        _ => {}
    }
    let raw_sum: usize = group.iter().map(|s| s.raw_len).sum();
    let body_total: usize = group.iter().map(|s| s.inner.len()).sum();
    let mut group_inner = Vec::with_capacity(group.len() * 16 + body_total + 8);
    put_var(&mut group_inner, group.len() as u64);
    let mut rel = 0_u64;
    for s in group {
        group_inner.extend_from_slice(&s.key.to_le_bytes());
        put_var(&mut group_inner, rel);
        put_var(&mut group_inner, s.inner.len() as u64);
        rel += s.inner.len() as u64;
    }
    for s in group {
        group_inner.extend_from_slice(&s.inner);
    }
    let compressed = compress_pack_payload(PACK_GROUP_MAGIC, &group_inner)?;
    if compressed.len() < raw_sum {
        let (offset, length) = (bytes.len() as u64, compressed.len() as u64);
        bytes.extend_from_slice(&compressed);
        for s in group {
            entries.insert(
                signed(s.key),
                Entry {
                    first: s.first,
                    key: s.key,
                    last: s.last,
                    length,
                    offset,
                    prev: s.prev,
                },
            );
        }
    } else {
        for s in group {
            let offset = bytes.len() as u64;
            write_raw_slice(bytes, s.frames);
            entries.insert(
                signed(s.key),
                Entry {
                    first: s.first,
                    key: s.key,
                    last: s.last,
                    length: bytes.len() as u64 - offset,
                    offset,
                    prev: s.prev,
                },
            );
        }
    }
    Ok(())
}

fn finish_pack(name: String, first: u64, last: u64, mut bytes: Vec<u8>, entries: &[Entry]) -> Pack {
    let at = bytes.len() as u64;
    let index = encode_index(entries);
    bytes.extend_from_slice(&index);
    Pack {
        at,
        bytes,
        first,
        last,
        length: index.len() as u64,
        name,
        slices: entries.len() as u64,
    }
}

fn build_pack(
    name: String,
    first: u64,
    last: u64,
    frames: &BTreeMap<i64, Vec<SpillFrame>>,
) -> Result<Pack, StoreError> {
    let mut bytes = Vec::new();
    if pack_mutated(PACK_MUTATION_SKIP_COMPRESS) {
        let mut entries = Vec::with_capacity(frames.len());
        for (key, slice_frames) in frames {
            let (Some(head), Some(tail)) = (slice_frames.first(), slice_frames.last()) else {
                continue;
            };
            let offset = bytes.len() as u64;
            write_raw_slice(&mut bytes, slice_frames);
            entries.push(Entry {
                first: head.seq,
                key: unsigned(*key),
                last: tail.seq,
                length: bytes.len() as u64 - offset,
                offset,
                prev: head.prev,
            });
        }
        return Ok(finish_pack(name, first, last, bytes, &entries));
    }
    let mut ordered_entries = BTreeMap::new();
    let mut small_group: Vec<PendingSlice<'_>> = Vec::new();
    let mut small_inner_bytes = 0_usize;
    for (raw_key, slice_frames) in frames {
        let (Some(head), Some(tail)) = (slice_frames.first(), slice_frames.last()) else {
            continue;
        };
        let key = unsigned(*raw_key);
        let raw_len = raw_slice_len(slice_frames);
        let inner = encode_session_inner(key, slice_frames)?;
        let pending = PendingSlice {
            key,
            first: head.seq,
            last: tail.seq,
            prev: head.prev,
            raw_len,
            inner,
            frames: slice_frames.as_slice(),
        };
        if frames.len() > 1 && raw_len < PACK_GROUP_SLICE_MAX {
            if !small_group.is_empty()
                && small_inner_bytes + pending.inner.len() > PACK_GROUP_BLOCK_MAX
            {
                flush_small_group(&mut bytes, &small_group, &mut ordered_entries)?;
                small_group.clear();
                small_inner_bytes = 0;
            }
            small_inner_bytes += pending.inner.len();
            small_group.push(pending);
        } else {
            write_slice_entry(&mut bytes, &mut ordered_entries, &pending)?;
        }
    }
    flush_small_group(&mut bytes, &small_group, &mut ordered_entries)?;
    let entries: Vec<Entry> = ordered_entries.into_values().collect();
    Ok(finish_pack(name, first, last, bytes, &entries))
}

impl Row {
    fn open(
        id: u64,
        seg: u64,
        tips: &OrdMap<u64, AgentTip>,
        tips_row: &mut u64,
        every: u64,
        first: bool,
    ) -> Self {
        let due = first || id - *tips_row >= every;
        if due {
            *tips_row = id;
        }
        Self {
            body: Vec::new(),
            dir: String::new(),
            id,
            seg,
            spills: Vec::new(),
            tips: if due { encode_tips(tips) } else { Vec::new() },
        }
    }

    const fn is_empty(&self) -> bool {
        self.dir.is_empty() && self.tips.is_empty()
    }

    const fn bound(&self, per_byte: u64) -> u64 {
        per_byte * (self.body.len() + self.tips.len()) as u64
            + self.dir.len() as u64
            + ROW_FIXED_MAX as u64
    }

    fn entry(&self, key: u64, frame: &Frame, prev: u64) -> String {
        let (off, len) = (self.body.len() + 1, frame.gate.len());
        let (coff, clen) = match (frame.spilled, frame.chunks.len()) {
            (_, 0) => (0, 0),
            (true, n) => (0, n),
            (false, n) => (off + len, n),
        };
        let sep = if self.dir.is_empty() { "" } else { "," };
        format!(
            "{sep}\"{}\":[{prev},{},{},{},{off},{len},{coff},{clen}]",
            signed(key),
            frame.seq,
            frame.root,
            signed(frame.check)
        )
    }

    fn place(
        &mut self,
        key: u64,
        frame: &Frame,
        entry: &str,
        tips: &mut OrdMap<u64, AgentTip>,
    ) -> Spot {
        let spot = Spot {
            len: frame.gate.len() as u64,
            off: self.body.len() as u64 + 1,
            row: self.id,
            seg: self.seg,
        };
        self.body.extend_from_slice(&frame.gate);
        if frame.spilled {
            self.spills.push((key, Arc::clone(&frame.chunks)));
        } else {
            self.body.extend_from_slice(&frame.chunks);
        }
        self.dir.push_str(entry);
        tips.insert(
            key,
            AgentTip {
                check: frame.check,
                last: frame.seq,
                root: frame.root,
                row: self.id,
            },
        );
        spot
    }

    fn dir(&self) -> String {
        format!("{{{}}}", self.dir)
    }
}

impl<H: Sql + ?Sized> ShardGates<H> {
    pub async fn open(
        host: Arc<H>,
        packs: Arc<dyn PackStore>,
        policy: ShardPolicy,
        opened: u64,
    ) -> Result<Self, StoreError> {
        if host.dialect() != SqlDialect::Sqlite {
            return Err(invalid("a gate shard runs only on SQLite"));
        }
        migrate_format(host.as_ref(), SHARD_FAMILY, &MIGRATIONS).await?;
        let mut sink = |_: usize, _: &[Option<&[u8]>]| Ok(());
        host.stream(
            SqlAccess::Write,
            Settle::Durable,
            "mws_shard_open",
            &[q(FIRST_SEGMENT, [Int(signed(opened))])],
            &mut sink,
        )
        .await?;
        let rows = rows_of(host.as_ref());
        Ok(Self {
            flushed: Notify::new(),
            host,
            packs,
            policy,
            rows,
            state: Atom::new(State {
                batch: 0,
                generation: 0,
                layout: 0,
                loaded: Loaded::Cold(0),
                maintaining: false,
                outcomes: OrdMap::default(),
                rolling: None,
                waiters: OrdMap::default(),
            }),
        })
    }

    #[must_use]
    pub fn waiting(&self) -> u64 {
        self.state.read(|s| match &s.loaded {
            Loaded::Warm(w) => w.pending.len() as u64,
            Loaded::Cold(_) => 0,
        })
    }

    const fn table(&self, seg: u64) -> &'static Table {
        let pair = match self.rows {
            Rows::Text => &HEX_TABLES,
            Rows::Binary => &RAW_TABLES,
        };
        &pair[(seg & 1) as usize]
    }

    fn layout(&self) -> u64 {
        self.state.read(|s| s.layout)
    }

    async fn stream(
        &self,
        access: SqlAccess,
        operation: &'static str,
        statements: &[SqlQuery<'_>],
        sink: &mut dyn SqlSink,
    ) -> Result<(), StoreError> {
        self.host
            .stream(access, Settle::Durable, operation, statements, sink)
            .await
    }

    async fn exec(
        &self,
        access: SqlAccess,
        operation: &'static str,
        statements: &[SqlQuery<'_>],
    ) -> Result<(), StoreError> {
        let mut sink = |_: usize, _: &[Option<&[u8]>]| Ok(());
        self.stream(access, operation, statements, &mut sink).await
    }

    async fn read_one_blob(
        &self,
        op: &'static str,
        key: &[u8],
        dup_err: &'static str,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let rows = self.rows;
        let mut body = None;
        let mut sink = |_: usize, cols: &[Option<&[u8]>]| {
            if body.is_some() {
                return Err(invalid(dup_err));
            }
            body = Some(blob(rows, cols, 0)?.into_owned());
            Ok(())
        };
        self.stream(
            SqlAccess::Read,
            op,
            &[q(sql_stmts(rows).template, [Bytes(key)])],
            &mut sink,
        )
        .await?;
        Ok(body)
    }

    async fn segments(&self) -> Result<OrdMap<u64, Segment>, StoreError> {
        let mut segments = OrdMap::default();
        let mut sink = |_: usize, cols: &[Option<&[u8]>]| {
            segments.insert(
                unsigned(int(cols, 0)?),
                Segment {
                    first: unsigned(int(cols, 1)?),
                    stage: Stage::parse(int(cols, 2)?)?,
                },
            );
            Ok(())
        };
        self.stream(
            SqlAccess::Read,
            "mws_shard_segments",
            &[q(SEGMENTS, [])],
            &mut sink,
        )
        .await?;
        Ok(segments)
    }

    async fn load(&self) -> Result<Warm, StoreError> {
        let segments = self.segments().await?;
        let (seg, current) = segment_current(&segments)?;
        if current.stage != Stage::Live {
            return Err(invalid(format!(
                "the shard's newest segment {seg} is not live"
            )));
        }
        let table = self.table(seg);
        let every = self.policy.tips_every.get();
        let window = Int(signed(every));
        let stmts = [
            q(table.last, []),
            q(table.tips, [window]),
            q(table.frames, [window]),
        ];
        let rows = self.rows;
        let (mut last, mut tipped, mut frames) = (None, None, Vec::new());
        let mut sink = |stmt: usize, cols: &[Option<&[u8]>]| {
            match stmt {
                0 => last = Some(unsigned(int(cols, 0)?)),
                1 => tipped = Some((unsigned(int(cols, 0)?), decode_tips(&blob(rows, cols, 1)?)?)),
                _ => frames.push((
                    unsigned(int(cols, 1)?),
                    AgentTip {
                        check: unsigned(int(cols, 4)?),
                        last: unsigned(int(cols, 2)?),
                        root: unsigned(int(cols, 3)?),
                        row: unsigned(int(cols, 0)?),
                    },
                )),
            }
            Ok(())
        };
        self.stream(SqlAccess::Read, "mws_shard_load", &stmts, &mut sink)
            .await?;
        let last_row = match last {
            Some(0) => current.first - 1,
            Some(row) => row,
            None => return Err(invalid("mws_shard_load answered no last row")),
        };
        let (tips_row, mut tips) = match tipped {
            Some(tipped) => tipped,
            None if current.first == 1 && last_row < every => (0, OrdMap::default()),
            None => {
                return Err(invalid(format!(
                    "segment {seg} holds no tips within its last {every} rows of {last_row}"
                )));
            }
        };
        for (key, tip) in frames {
            if tip.row >= tips_row {
                tips.insert(key, tip);
            }
        }
        Ok(Warm {
            last_row,
            segments,
            tips,
            tips_row,
            ..Warm::default()
        })
    }

    async fn warm(&self) -> Result<(), StoreError> {
        loop {
            let cold = self.state.read(|s| match s.loaded {
                Loaded::Warm(_) => None,
                Loaded::Cold(generation) => Some(generation),
            });
            let Some(generation) = cold else {
                return Ok(());
            };
            let warm = self.load().await?;
            self.state.update(|s| {
                if matches!(s.loaded, Loaded::Cold(at) if at == generation) {
                    s.loaded = Loaded::Warm(warm.clone());
                }
            });
        }
    }

    async fn read_warm<T>(&self, f: impl Fn(&State, &Warm) -> T) -> Result<T, StoreError> {
        loop {
            self.warm().await?;
            if let Some(val) = self.state.read(|s| match &s.loaded {
                Loaded::Warm(w) => Some(f(s, w)),
                Loaded::Cold(_) => None,
            }) {
                return Ok(val);
            }
        }
    }

    async fn durable(&self, key: u64) -> Result<Option<AgentTip>, StoreError> {
        self.read_warm(|_, w| w.tips.get(&key).copied()).await
    }

    async fn view(
        &self,
        key: u64,
    ) -> Result<(OrdMap<u64, Segment>, u64, Option<Vector<Spot>>), StoreError> {
        self.read_warm(|s, w| (w.segments.clone(), s.layout, w.index.get(&key).cloned()))
            .await
    }

    async fn exclusive<T>(
        &self,
        check: impl Fn(&Warm) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        loop {
            self.warm().await?;
            let notified = self.flushed.notified();
            let taken = self.state.modify(|s| {
                let Loaded::Warm(w) = &s.loaded else {
                    return Err(None);
                };
                if s.maintaining {
                    return Err(Some(None));
                }
                let checked = check(w).map_err(|e| Some(Some(e)))?;
                s.maintaining = true;
                Ok(checked)
            });
            match taken {
                Ok(val) => return Ok(val),
                Err(Some(Some(e))) => return Err(e),
                Err(Some(None)) => notified.await,
                Err(None) => {}
            }
        }
    }

    async fn owner(&self, session: &Session) -> Result<Option<String>, StoreError> {
        let mut owner = None;
        let mut sink = |_: usize, cols: &[Option<&[u8]>]| {
            owner = Some(read_utf8(cols, 0, "session id")?);
            Ok(())
        };
        self.stream(
            SqlAccess::Read,
            "mws_shard_session",
            &[q(SESSION, [Int(signed(session.key()))])],
            &mut sink,
        )
        .await?;
        Ok(owner)
    }

    fn collides(session: &Session) -> StoreError {
        StoreError::NotCommitted(format!(
            "session {} shares its key with another session",
            session.id()
        ))
    }

    async fn tip_now(&self, session: &Session) -> Result<Option<Tip>, StoreError> {
        if let Some(tip) = self.durable(session.key()).await? {
            return Ok(Some(Tip {
                head: tip.head(),
                check: Some(tip.check),
            }));
        }
        match self.owner(session).await? {
            None => Ok(None),
            Some(owner) if owner == session.id() => Ok(Some(Tip {
                head: AgentTip::default().head(),
                check: None,
            })),
            Some(_) => Err(Self::collides(session)),
        }
    }

    async fn fenced(&self, session: &Session) -> GateError {
        match self.tip_now(session).await {
            Ok(Some(tip)) => GateError::Fenced { head: tip.head },
            Ok(None) => GateError::Backend(StoreError::NotCommitted(
                "the session was never claimed".to_owned(),
            )),
            Err(error) => GateError::Backend(error),
        }
    }

    fn spills(&self, gate: usize, chunks: usize) -> Result<bool, StoreError> {
        let Some(limit) = self.host.row_bytes_max() else {
            return Ok(false);
        };
        let per_byte = sql_stmts(self.rows).per_byte;
        let fixed = (ROW_FIXED_MAX + DIR_ENTRY_MAX) as u64;
        if fixed + per_byte * gate as u64 > limit {
            return Err(invalid(format!(
                "a gate of {gate} bytes exceeds the host's {limit}-byte row limit"
            )));
        }
        Ok(fixed + per_byte * (gate + chunks) as u64 > limit)
    }

    fn build(
        &self,
        frames: &OrdMap<u64, Frame>,
        warm: &Warm,
        opened: Option<u64>,
    ) -> Result<Built, StoreError> {
        let limit = self.host.row_bytes_max();
        let per_byte = sql_stmts(self.rows).per_byte;
        let every = self.policy.tips_every.get();
        let (current, _) = warm.current()?;
        let seg = current + u64::from(opened.is_some());
        let fits =
            |row: &Row, extra: u64| limit.is_none_or(|lim| row.bound(per_byte) + extra <= lim);
        let (mut tips, mut tips_row) = (warm.tips.clone(), warm.tips_row);
        let (mut rows, mut spots) = (Vec::new(), Vec::with_capacity(frames.len()));
        let mut row = Row::open(
            warm.last_row + 1,
            seg,
            &tips,
            &mut tips_row,
            every,
            opened.is_some(),
        );
        for (key, frame) in frames.iter() {
            let entry = loop {
                if !fits(&row, 0) {
                    return Err(invalid(format!(
                        "the shard's tips of {} sessions exceed the host's row limit",
                        tips.len()
                    )));
                }
                let prev = tips.get(key).map_or(0, |t| t.row);
                let entry = row.entry(*key, frame, prev);
                let bytes = frame.gate.len() + if frame.spilled { 0 } else { frame.chunks.len() };
                let split = sim::mutated(Mutation::ShardRowPerFrame) && !row.dir.is_empty();
                if row.is_empty()
                    || (!split && fits(&row, per_byte * bytes as u64 + entry.len() as u64))
                {
                    break entry;
                }
                let id = row.id + 1;
                rows.push(row);
                row = Row::open(id, seg, &tips, &mut tips_row, every, false);
            };
            spots.push((
                *key,
                row.place(*key, frame, &entry, &mut tips),
                frame.root == frame.seq,
            ));
        }
        rows.push(row);
        let mut flushed = Flushed {
            frames: frames.len() as u64,
            rolled: opened.is_some(),
            rows: rows.len() as u64,
            ..Flushed::default()
        };
        for r in &rows {
            flushed.bytes += (r.body.len() + r.dir.len() + r.tips.len()) as u64;
            flushed.tips += u64::from(!r.tips.is_empty());
        }
        Ok(Built {
            flushed,
            last_row: rows.last().map_or(warm.last_row, |r| r.id),
            opened,
            rows,
            seg,
            spots,
            tips,
            tips_row,
        })
    }

    fn piece_room(&self, row: u64, key: u64) -> Result<usize, StoreError> {
        let limit = self
            .host
            .row_bytes_max()
            .ok_or_else(|| invalid("a chunk spills without a host row limit"))?;
        let fixed =
            row.to_string().len() as u64 + I64_TEXT_MAX as u64 * 2 + key.to_string().len() as u64;
        limit
            .checked_sub(fixed)
            .map(|r| r / sql_stmts(self.rows).per_byte)
            .and_then(|r| usize::try_from(r).ok())
            .filter(|&r| r > 0)
            .ok_or_else(|| {
                invalid(format!(
                    "the host's {limit}-byte row limit leaves no room for a chunk piece"
                ))
            })
    }

    async fn write(&self, built: &mut Built) -> Result<(), StoreError> {
        let table = self.table(built.seg);
        let dirs: Vec<String> = built.rows.iter().map(Row::dir).collect();
        let mut pieces = Vec::new();
        for row in &built.rows {
            for (key, chunks) in &row.spills {
                let room = self.piece_room(row.id, *key)?;
                for (piece, bytes) in chunks.chunks(room).enumerate() {
                    pieces.push((row.id, *key, piece as u64, bytes));
                }
            }
        }
        built.flushed.spilled = pieces.len() as u64;
        let mut stmts = Vec::with_capacity(built.rows.len() + pieces.len() + 3);
        let first = built.rows.first().map_or(0, |r| r.id);
        if let Some(opened) = built.opened {
            stmts.extend([
                q(table.create_shard, []),
                q(table.create_spill, []),
                q(
                    OPEN_SEGMENT,
                    [
                        Int(signed(built.seg)),
                        Int(signed(first)),
                        Int(signed(opened)),
                    ],
                ),
            ]);
        }
        for (row, dir) in built.rows.iter().zip(&dirs) {
            stmts.push(q(
                table.flush,
                [
                    Int(signed(row.id)),
                    Bytes(&row.body),
                    Text(dir),
                    Bytes(&row.tips),
                ],
            ));
        }
        for &(row, key, piece, bytes) in &pieces {
            stmts.push(q(
                table.spill,
                [
                    Int(signed(row)),
                    Int(signed(key)),
                    Int(signed(piece)),
                    Bytes(bytes),
                ],
            ));
        }
        self.exec(SqlAccess::Write, "mws_shard_flush", &stmts).await
    }

    pub async fn flush(&self) -> Result<Flushed, StoreError> {
        let taken = self.state.modify(|s| {
            let batch = s.batch;
            let Loaded::Warm(w) = &mut s.loaded else {
                return Err(());
            };
            let current = w.current().map_or(0, |(seg, _)| seg);
            let rolling = s
                .rolling
                .filter(|(from, _)| *from == current)
                .map(|(_, o)| o);
            if w.flushing || (w.pending.is_empty() && rolling.is_none()) {
                return Err(());
            }
            let frames = std::mem::take(&mut w.pending);
            w.flying = frames.keys().copied().collect();
            w.flushing = true;
            let snapshot = w.clone();
            s.batch += 1;
            Ok((batch, frames, snapshot, rolling))
        });
        let Ok((batch, frames, warm, opened)) = taken else {
            return Ok(Flushed::default());
        };
        let written = match self.build(&frames, &warm, opened) {
            Ok(mut built) => self.write(&mut built).await.map(|()| built),
            Err(error) => Err(error),
        };
        self.state.update(|s| {
            let outcome = if written.is_ok() {
                Outcome::Landed
            } else {
                Outcome::Lost
            };
            if s.waiters.contains_key(&batch) {
                s.outcomes.insert(batch, outcome);
            }
            match (&written, &mut s.loaded) {
                (Ok(built), Loaded::Warm(w)) => {
                    let stale = sim::mutated(Mutation::ShardIndexStale);
                    for &(key, spot, root) in &built.spots {
                        if let Some(spots) = w.index.get(&key) {
                            let mut next = if root && !stale {
                                Vector::new()
                            } else {
                                spots.clone()
                            };
                            next.push_back(spot);
                            w.index.insert(key, next);
                        }
                    }
                    if let (Some(_), Some(row)) = (built.opened, built.rows.first()) {
                        w.segments.insert(
                            built.seg,
                            Segment {
                                first: row.id,
                                stage: Stage::Live,
                            },
                        );
                    }
                    if s.rolling.is_some_and(|(from, _)| from < built.seg) {
                        s.rolling = None;
                    }
                    w.flushing = false;
                    w.flying = OrdSet::default();
                    w.last_row = built.last_row;
                    w.tips = built.tips.clone();
                    w.tips_row = built.tips_row;
                }
                (Ok(_), Loaded::Cold(_)) => {}
                (Err(_), _) => {
                    if opened.is_some() {
                        s.rolling = None;
                    }
                    s.lose();
                }
            }
        });
        self.flushed.notify_waiters();
        written.map(|b| b.flushed)
    }

    pub async fn roll(&self, opened: u64) -> Result<(), StoreError> {
        loop {
            self.warm().await?;
            let set = self.state.modify(|s| {
                let Loaded::Warm(w) = &s.loaded else {
                    return Ok(false);
                };
                let (seg, _) = w.current()?;
                if let Some(prior) = seg.checked_sub(1).and_then(|p| w.segments.get(&p))
                    && prior.stage == Stage::Live
                {
                    return Err(invalid(format!(
                        "segment {} still holds live tables: spill or expire it before rolling",
                        seg - 1
                    )));
                }
                s.rolling = Some((seg, opened));
                Ok(true)
            })?;
            if set {
                return Ok(());
            }
        }
    }

    fn closed(warm: &Warm, seg: u64) -> Result<Segment, StoreError> {
        let (current, _) = warm.current()?;
        match warm.segments.get(&seg) {
            Some(&s) if seg < current => Ok(s),
            Some(_) => Err(invalid(format!(
                "segment {seg} is the shard's current segment"
            ))),
            None => Err(invalid(format!("the shard holds no segment {seg}"))),
        }
    }

    async fn settle_layout(&self, seg: u64, stage: Stage, done: bool) {
        if done {
            self.state.update(|s| {
                s.layout += 1;
                s.maintaining = false;
                if let Loaded::Warm(w) = &mut s.loaded
                    && let Some(segment) = w.segments.get(&seg).copied()
                {
                    w.segments.insert(seg, Segment { stage, ..segment });
                    w.index = OrdMap::default();
                }
            });
        } else {
            let segments = self.segments().await;
            self.state.update(|s| {
                s.layout += 1;
                s.maintaining = false;
                match (&segments, &mut s.loaded) {
                    (Ok(segs), Loaded::Warm(w)) => {
                        w.segments = segs.clone();
                        w.index = OrdMap::default();
                    }
                    (Ok(_), Loaded::Cold(_)) => {}
                    (Err(_), _) => s.lose(),
                }
            });
        }
        self.flushed.notify_waiters();
    }

    pub async fn spill(&self, seg: u64, pack_bytes: NonZeroU64) -> Result<Spilled, StoreError> {
        let segment = self
            .exclusive(|w| {
                let s = Self::closed(w, seg)?;
                match s.stage {
                    Stage::Live => Ok(s),
                    stage => Err(invalid(format!("segment {seg} is {stage:?}, not live"))),
                }
            })
            .await?;
        let spilled = self.spill_now(seg, segment.first, pack_bytes.get()).await;
        self.settle_layout(seg, Stage::Packed, spilled.is_ok())
            .await;
        spilled
    }

    async fn bound(
        &self,
        seg: u64,
        after: u64,
        pack_bytes: u64,
    ) -> Result<Option<u64>, StoreError> {
        let mut last = None;
        let mut sink = |_: usize, cols: &[Option<&[u8]>]| {
            last = Some(unsigned(int(cols, 0)?));
            Ok(())
        };
        self.stream(
            SqlAccess::Read,
            "mws_shard_pack_bound",
            &[q(
                self.table(seg).bound,
                [Int(signed(after)), Int(signed(pack_bytes))],
            )],
            &mut sink,
        )
        .await?;
        Ok(last)
    }

    async fn spill_rows(
        &self,
        seg: u64,
        after: u64,
        last: u64,
    ) -> Result<BTreeMap<i64, Vec<SpillFrame>>, StoreError> {
        let table = self.table(seg);
        let range = [Int(signed(after)), Int(signed(last))];
        let stmts = [q(table.packed, range.clone()), q(table.pieces, range)];
        let rows = self.rows;
        let (mut read, mut pieces) = (Vec::new(), BTreeMap::<(u64, i64), Vec<u8>>::new());
        let mut sink = |stmt: usize, cols: &[Option<&[u8]>]| {
            if stmt == 0 {
                let (coff, clen) = (unsigned(int(cols, 6)?), unsigned(int(cols, 7)?));
                read.push((
                    int(cols, 0)?,
                    unsigned(int(cols, 3)?),
                    SpillFrame {
                        chunks: blob(rows, cols, 5)?.into_owned(),
                        gate: blob(rows, cols, 4)?.into_owned(),
                        prev: unsigned(int(cols, 2)?),
                        seq: unsigned(int(cols, 1)?),
                    },
                    (coff == 0 && clen > 0).then_some(clen),
                ));
            } else {
                pieces
                    .entry((unsigned(int(cols, 0)?), int(cols, 1)?))
                    .or_default()
                    .extend_from_slice(&blob(rows, cols, 2)?);
            }
            Ok(())
        };
        self.stream(SqlAccess::Read, "mws_shard_pack_read", &stmts, &mut sink)
            .await?;
        let mut frames: BTreeMap<i64, Vec<SpillFrame>> = BTreeMap::new();
        for (key, row, mut frame, spilled) in read {
            if let Some(clen) = spilled {
                frame.chunks = pieces.remove(&(row, key)).unwrap_or_default();
                if frame.chunks.len() as u64 != clen {
                    return Err(invalid(format!(
                        "row {row} spills {} of {clen} chunk bytes",
                        frame.chunks.len()
                    )));
                }
            }
            let slice = frames.entry(key).or_default();
            if let Some(before) = slice.last()
                && before.seq + 1 != frame.seq
            {
                return Err(invalid(format!(
                    "segment {seg} skips from {} to {} for a session",
                    before.seq + 1,
                    frame.seq
                )));
            }
            slice.push(frame);
        }
        if let Some(((row, _), _)) = pieces.first_key_value() {
            return Err(invalid(format!(
                "row {row} holds chunk pieces no frame of segment {seg} names"
            )));
        }
        Ok(frames)
    }

    async fn spill_now(
        &self,
        seg: u64,
        first: u64,
        pack_bytes: u64,
    ) -> Result<Spilled, StoreError> {
        let early = sim::mutated(Mutation::SpillDropsBeforePut);
        let (mut packs, mut spilled, mut after) = (Vec::new(), Spilled::default(), first - 1);
        while let Some(last) = self.bound(seg, after, pack_bytes).await? {
            let frames = self.spill_rows(seg, after, last).await?;
            if !frames.is_empty() {
                let mut pack =
                    build_pack(format!("{seg}-{}", packs.len()), after + 1, last, &frames)?;
                spilled.bytes += pack.bytes.len() as u64;
                spilled.frames += frames.values().map(|s| s.len() as u64).sum::<u64>();
                spilled.packs += 1;
                spilled.slices += pack.slices;
                if !early {
                    self.packs.put(&pack.name, &pack.bytes).await?;
                    pack.bytes = Vec::new();
                }
                packs.push(pack);
            }
            after = last;
        }
        let table = self.table(seg);
        let mut stmts = Vec::with_capacity(packs.len() + 3);
        for p in &packs {
            stmts.push(q(
                PUT_PACK,
                [
                    Int(signed(p.first)),
                    Int(signed(p.last)),
                    Int(signed(seg)),
                    Text(&p.name),
                    Int(signed(p.at)),
                    Int(signed(p.length)),
                ],
            ));
        }
        stmts.push(q(PACKED, [Int(signed(seg))]));
        let (shard_sql, spill_sql) = if sim::mutated(Mutation::SpillDeletesRows) {
            (table.clear_shard, table.clear_spill)
        } else {
            (table.drop_shard, table.drop_spill)
        };
        stmts.extend([q(shard_sql, []), q(spill_sql, [])]);
        self.exec(SqlAccess::Write, "mws_shard_spill", &stmts)
            .await?;
        if early {
            for p in &packs {
                self.packs.put(&p.name, &p.bytes).await?;
            }
        }
        Ok(spilled)
    }

    pub async fn expire(&self, seg: u64) -> Result<u64, StoreError> {
        let segment = self.exclusive(|w| Self::closed(w, seg)).await?;
        let expired = self.expire_now(seg, segment.stage).await;
        self.settle_layout(seg, Stage::Expired, expired.is_ok())
            .await;
        expired
    }

    async fn expire_now(&self, seg: u64, stage: Stage) -> Result<u64, StoreError> {
        let (table, id) = (self.table(seg), Int(signed(seg)));
        let stmts: Vec<SqlQuery<'_>> = match stage {
            Stage::Live => vec![
                q(table.drop_shard, []),
                q(table.drop_spill, []),
                q(EXPIRED, [id]),
            ],
            Stage::Packed => vec![q(EXPIRED, [id]), q(PACKS, [id])],
            Stage::Expired => vec![q(PACKS, [id])],
        };
        let access = if stage == Stage::Expired {
            SqlAccess::Read
        } else {
            SqlAccess::Write
        };
        let mut names = Vec::new();
        let mut sink = |_: usize, cols: &[Option<&[u8]>]| {
            if cols.first().copied().flatten().is_some() {
                names.push(read_utf8(cols, 0, "pack name")?);
            }
            Ok(())
        };
        self.stream(access, "mws_shard_expire", &stmts, &mut sink)
            .await?;
        if stage == Stage::Live {
            return Ok(0);
        }
        for name in &names {
            self.packs.delete(name).await?;
        }
        self.exec(SqlAccess::Write, "mws_shard_forget", &[q(FORGET, [id])])
            .await?;
        Ok(names.len() as u64)
    }

    async fn slice(
        &self,
        row: u64,
        key: u64,
        indexes: &mut BTreeMap<String, Vec<Entry>>,
    ) -> Result<Slice, StoreError> {
        let mut found = None;
        let mut sink = |_: usize, cols: &[Option<&[u8]>]| {
            found = Some((
                read_utf8(cols, 0, "pack name")?,
                unsigned(int(cols, 1)?),
                unsigned(int(cols, 2)?),
                unsigned(int(cols, 3)?),
            ));
            Ok(())
        };
        self.stream(
            SqlAccess::Read,
            "mws_shard_pack",
            &[q(PACK, [Int(signed(row))])],
            &mut sink,
        )
        .await?;
        let missing = || invalid(format!("no pack holds row {row} for session key {key}"));
        let (name, at, length, last) = found.ok_or_else(missing)?;
        if row > last {
            return Err(missing());
        }
        if !indexes.contains_key(&name) {
            let index = decode_index(&self.packs.get(&name, at, length).await?)?;
            indexes.insert(name.clone(), index);
        }
        let entry = indexes
            .get(&name)
            .and_then(|idx| idx.iter().find(|e| e.key == key))
            .copied()
            .ok_or_else(missing)?;
        Ok(Slice { entry, name })
    }

    async fn step(
        &self,
        seg: u64,
        key: u64,
        row: u64,
        first: u64,
    ) -> Result<(u64, u64), StoreError> {
        let p = path(key);
        let mut stepped = None;
        let mut sink = |_: usize, cols: &[Option<&[u8]>]| {
            stepped = Some((unsigned(int(cols, 0)?), unsigned(int(cols, 1)?)));
            Ok(())
        };
        self.stream(
            SqlAccess::Read,
            "mws_shard_steps",
            &[q(
                self.table(seg).steps,
                [Text(&p), Int(signed(row)), Int(signed(first))],
            )],
            &mut sink,
        )
        .await?;
        stepped.ok_or_else(|| invalid(format!("segment {seg} holds no row {row} for a session")))
    }

    #[allow(clippy::too_many_arguments)]
    async fn walk_live(
        &self,
        seg: u64,
        key: u64,
        row: u64,
        first: u64,
        crossing: bool,
        expected: &mut u64,
        sink: &mut dyn LiveSink,
        spots: &mut Vector<Spot>,
        emitted: &mut u64,
    ) -> Result<Option<(u64, u64)>, StoreError> {
        let p = path(key);
        let rows = self.rows;
        let (mut started, mut crossed) = (false, None);
        let mut gates = |_: usize, cols: &[Option<&[u8]>]| {
            let seq = unsigned(int(cols, 0)?);
            if !started {
                started = true;
                if crossing && seq > *expected {
                    crossed = Some((seq, unsigned(int(cols, 5)?)));
                }
            }
            if crossed.is_some() {
                return Ok(());
            }
            if seq != *expected {
                return Err(invalid(format!(
                    "the live gates skip from {expected} to {seq}"
                )));
            }
            sink.gate(seq, &blob(rows, cols, 1)?)?;
            spots.push_back(Spot {
                len: unsigned(int(cols, 4)?),
                off: unsigned(int(cols, 3)?),
                row: unsigned(int(cols, 2)?),
                seg,
            });
            *expected += 1;
            *emitted += 1;
            Ok(())
        };
        self.stream(
            SqlAccess::Read,
            "mws_shard_live",
            &[q(
                self.table(seg).live,
                [Text(&p), Int(signed(row)), Int(signed(first))],
            )],
            &mut gates,
        )
        .await?;
        if !started {
            return Err(invalid(format!(
                "segment {seg} holds no row {row} for a session"
            )));
        }
        Ok(crossed)
    }

    async fn live_indexed(
        &self,
        head: Head,
        spots: &Vector<Spot>,
        skip: usize,
        segments: &OrdMap<u64, Segment>,
        sink: &mut dyn LiveSink,
        emitted: &mut u64,
    ) -> Result<(), StoreError> {
        let mut groups: Vec<(u64, String)> = Vec::new();
        for spot in spots.iter().skip(skip) {
            match groups.last_mut() {
                Some((seg, list)) if *seg == spot.seg => {
                    let _ = write!(list, ",[{},{},{}]", spot.row, spot.off, spot.len);
                }
                _ => groups.push((
                    spot.seg,
                    format!("[[{},{},{}]", spot.row, spot.off, spot.len),
                )),
            }
        }
        for (seg, list) in &mut groups {
            if segments.get(seg).map(|s| s.stage) != Some(Stage::Live) {
                return Err(invalid(format!(
                    "the gate index names segment {seg}, which is not live"
                )));
            }
            list.push(']');
        }
        let stmts: Vec<_> = groups
            .iter()
            .map(|(seg, list)| q(self.table(*seg).indexed, [Text(list)]))
            .collect();
        let rows = self.rows;
        let mut seq = head.last + 1 - (spots.len() - skip) as u64;
        let mut gates = |_: usize, cols: &[Option<&[u8]>]| {
            sink.gate(seq, &blob(rows, cols, 0)?)?;
            seq += 1;
            *emitted += 1;
            Ok(())
        };
        self.stream(SqlAccess::Read, "mws_shard_live", &stmts, &mut gates)
            .await?;
        if seq != head.last + 1 {
            return Err(invalid(format!(
                "the indexed live gates end at {} below the head's {}",
                seq - 1,
                head.last
            )));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn live_walk(
        &self,
        key: u64,
        tip: AgentTip,
        head: Head,
        first: u64,
        segments: &OrdMap<u64, Segment>,
        sink: &mut dyn LiveSink,
        emitted: &mut u64,
    ) -> Result<Option<Vector<Spot>>, StoreError> {
        let (mut indexes, mut hops, mut spots) = (BTreeMap::new(), Vec::new(), Vector::new());
        let (mut row, mut earliest, mut expected) = (tip.row, head.last + 1, first);
        loop {
            if row == 0 {
                return Err(invalid(format!(
                    "the live gates end at {earliest} above the session's first {first}"
                )));
            }
            let (seg, segment) = segment_of(segments, row)?;
            match segment.stage {
                Stage::Expired => {
                    return Err(StoreError::Compacted {
                        after: first - 1,
                        floor: earliest - 1,
                    });
                }
                Stage::Packed => {
                    let slice = self.slice(row, key, &mut indexes).await?;
                    let (start, prev) = (slice.entry.first, slice.entry.prev);
                    hops.push(Hop::Packed(slice));
                    if start <= first {
                        break;
                    }
                    (earliest, row) = (start, prev);
                }
                Stage::Live if hops.is_empty() => {
                    let Some((seq, prev)) = self
                        .walk_live(
                            seg,
                            key,
                            row,
                            first,
                            true,
                            &mut expected,
                            sink,
                            &mut spots,
                            emitted,
                        )
                        .await?
                    else {
                        return Ok(Some(spots));
                    };
                    hops.push(Hop::Live { seg, row });
                    (earliest, row) = (seq, prev);
                }
                Stage::Live => {
                    let (seq, prev) = self.step(seg, key, row, first).await?;
                    hops.push(Hop::Live { seg, row });
                    if seq <= first {
                        break;
                    }
                    (earliest, row) = (seq, prev);
                }
            }
        }
        let mut indexable = true;
        for hop in hops.iter().rev() {
            match hop {
                Hop::Packed(slice) => {
                    indexable = false;
                    let bytes = self
                        .packs
                        .get(&slice.name, slice.entry.offset, slice.entry.length)
                        .await?;
                    for frame in decode_pack_slice(&bytes, &slice.entry)? {
                        if frame.seq < first {
                            continue;
                        }
                        if frame.seq != expected {
                            return Err(invalid(format!(
                                "the live gates skip from {expected} to {}",
                                frame.seq
                            )));
                        }
                        sink.gate(frame.seq, &frame.gate)?;
                        expected += 1;
                        *emitted += 1;
                    }
                }
                Hop::Live { seg, row } => {
                    self.walk_live(
                        *seg,
                        key,
                        *row,
                        first,
                        false,
                        &mut expected,
                        sink,
                        &mut spots,
                        emitted,
                    )
                    .await?;
                }
            }
        }
        if expected != head.last + 1 {
            return Err(invalid(format!(
                "the live gates end at {} below the head's {}",
                expected - 1,
                head.last
            )));
        }
        Ok(indexable.then_some(spots))
    }

    pub async fn live_after(
        &self,
        session: &Session,
        after: u64,
        sink: &mut dyn LiveSink,
    ) -> Result<Head, StoreError> {
        let after = if pack_mutated(PACK_MUTATION_LIVE_AFTER_IGNORES_FLOOR) {
            0
        } else {
            after
        };
        let Some(tip) = self.durable(session.key()).await? else {
            return match self.owner(session).await? {
                Some(owner) if owner == session.id() => {
                    let head = AgentTip::default().head();
                    sink.head(head)?;
                    Ok(head)
                }
                Some(_) => Err(Self::collides(session)),
                None => Err(StoreError::NotCommitted(
                    "the session was never claimed".to_owned(),
                )),
            };
        };
        let head = tip.head();
        sink.head(head)?;
        if after >= head.last {
            return Ok(head);
        }
        let first = head.first().max(after.saturating_add(1));
        let (full, key) = (first == head.first(), session.key());
        let (live, tail) = (head.last + 1 - head.first(), head.last + 1 - first);
        loop {
            let (segments, layout, indexed) = self.view(key).await?;
            let mut emitted = 0;
            let indexed_skip = indexed.as_ref().and_then(|spots| {
                if spots.len() as u64 == live {
                    usize::try_from(live - tail).ok()
                } else if full && sim::mutated(Mutation::ShardIndexStale) {
                    Some(0)
                } else {
                    None
                }
            });
            let read = match (indexed.as_ref(), indexed_skip) {
                (Some(spots), Some(skip)) => self
                    .live_indexed(head, spots, skip, &segments, sink, &mut emitted)
                    .await
                    .map(|()| None),
                _ => {
                    self.live_walk(key, tip, head, first, &segments, sink, &mut emitted)
                        .await
                }
            };
            match read {
                Err(_) if emitted == 0 && self.layout() != layout => {}
                Err(error) => return Err(error),
                Ok(spots) => {
                    if full && let Some(spots) = spots {
                        self.state.update(|s| {
                            if let Loaded::Warm(w) = &mut s.loaded
                                && w.tips.get(&key).is_some_and(|now| now.last == head.last)
                            {
                                w.index.insert(key, spots.clone());
                            }
                        });
                    }
                    return Ok(head);
                }
            }
        }
    }

    async fn chunks_read(
        &self,
        key: u64,
        tip: AgentTip,
        seqs: &[u64],
        list: &str,
        segments: &OrdMap<u64, Segment>,
    ) -> Result<BTreeMap<u64, Vec<u8>>, StoreError> {
        let first = tip.head().first();
        let (mut packed, mut indexes) = (BTreeMap::<u64, Vec<u8>>::new(), BTreeMap::new());
        let (mut row, mut earliest) = (tip.row, tip.last + 1);
        let p = path(key);
        let rows = self.rows;
        loop {
            let missing = |packed: &BTreeMap<u64, Vec<u8>>, below: u64| {
                seqs.iter()
                    .any(|seq| *seq >= first && *seq < below && !packed.contains_key(seq))
            };
            if row == 0 || !missing(&packed, earliest) {
                return Ok(packed);
            }
            let (seg, segment) = segment_of(segments, row)?;
            match segment.stage {
                Stage::Expired => {
                    return Err(StoreError::Compacted {
                        after: first - 1,
                        floor: earliest - 1,
                    });
                }
                Stage::Packed => {
                    let slice = self.slice(row, key, &mut indexes).await?;
                    let bytes = self
                        .packs
                        .get(&slice.name, slice.entry.offset, slice.entry.length)
                        .await?;
                    for f in decode_pack_slice(&bytes, &slice.entry)? {
                        if f.seq >= first
                            && !f.chunks.is_empty()
                            && seqs.binary_search(&f.seq).is_ok()
                        {
                            packed.insert(f.seq, f.chunks);
                        }
                    }
                    if slice.entry.first <= first {
                        return Ok(packed);
                    }
                    (earliest, row) = (slice.entry.first, slice.entry.prev);
                }
                Stage::Live => {
                    let table = self.table(seg);
                    let base_p = [Text(&p), Int(signed(row)), Int(signed(first)), Text(list)];
                    let mut spill_p = base_p.to_vec();
                    spill_p.push(Int(signed(key)));
                    let stmts = [q(table.chunked, base_p), q(table.spilled, spill_p)];
                    let mut collect = |_: usize, cols: &[Option<&[u8]>]| {
                        packed
                            .entry(unsigned(int(cols, 0)?))
                            .or_default()
                            .extend_from_slice(&blob(rows, cols, 1)?);
                        Ok(())
                    };
                    self.stream(SqlAccess::Read, "mws_shard_chunks", &stmts, &mut collect)
                        .await?;
                    if !missing(&packed, earliest) {
                        return Ok(packed);
                    }
                    let (seq, prev) = self.step(seg, key, row, first).await?;
                    if seq <= first {
                        return Ok(packed);
                    }
                    (earliest, row) = (seq, prev);
                }
            }
        }
    }
}

impl<H: Sql + ?Sized> GateStore for ShardGates<H> {
    fn keeps_snapshots(&self) -> bool {
        true
    }

    fn put_snapshot<'a>(
        &'a self,
        s: &'a Session,
        b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if pack_mutated(PACK_MUTATION_SNAPSHOT_DROPPED) {
                return Ok(());
            }
            let key = snapshot_key(s);
            self.exec(
                SqlAccess::Write,
                "mws_shard_put_snapshot",
                &[q(
                    sql_stmts(self.rows).put_snapshot,
                    [Bytes(&key), Bytes(b)],
                )],
            )
            .await
        })
    }

    fn snapshot<'a>(
        &'a self,
        s: &'a Session,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(async move {
            self.read_one_blob(
                "mws_shard_snapshot",
                &snapshot_key(s),
                "mws_template answered more than one snapshot row",
            )
            .await
        })
    }

    fn put_snapshot_rows<'a>(
        &'a self,
        s: &'a Session,
        w: SnapshotRows<'a>,
    ) -> StoreFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            if pack_mutated(PACK_MUTATION_SNAPSHOT_DROPPED) {
                return Ok(false);
            }
            let st = sql_stmts(self.rows);
            let keys = SnapshotKeys::new(s, &w);
            if !w.fits(keys.key(), st.per_byte, self.host.row_bytes_max()) {
                return Ok(false);
            }
            let sql = SnapshotSql {
                put: st.put_snapshot,
                drop_one: st.drop_record,
                drop_range: st.drop_records,
            };
            let bodies: Vec<_> = w.rows.iter().map(|(_, b)| b.read()).collect();
            self.exec(
                SqlAccess::Write,
                "mws_shard_put_snapshot",
                &keys.queries(w, &bodies, &sql),
            )
            .await?;
            Ok(true)
        })
    }

    fn snapshot_rows<'a>(
        &'a self,
        s: &'a Session,
        sink: &'a mut dyn SnapshotSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let rows = self.rows;
            let (start, end) = snapshot_rows_range(s);
            let prefix = start.len();
            let mut each =
                |_: usize, cols: &[Option<&[u8]>]| snapshot_row(rows, prefix, cols, sink);
            self.stream(
                SqlAccess::Read,
                "mws_shard_snapshot",
                &[q(sql_stmts(rows).records, [Bytes(&start), Bytes(&end)])],
                &mut each,
            )
            .await
        })
    }

    fn claim<'a>(&'a self, s: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            let key = Int(signed(s.key()));
            let mut owner = None;
            let mut sink = |stmt: usize, cols: &[Option<&[u8]>]| {
                if stmt == 1 {
                    owner = Some(read_utf8(cols, 0, "session id")?);
                }
                Ok(())
            };
            self.stream(
                SqlAccess::Write,
                "mws_shard_claim",
                &[q(ENROL, [key, Text(s.id())]), q(SESSION, [key])],
                &mut sink,
            )
            .await?;
            if owner.as_deref() != Some(s.id()) {
                return Err(Self::collides(s));
            }
            Ok(self.durable(s.key()).await?.unwrap_or_default().head())
        })
    }

    fn tip<'a>(&'a self, s: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        Box::pin(self.tip_now(s))
    }

    fn append<'a>(
        &'a self,
        s: &'a Session,
        head: Head,
        gate: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            let (key, seq) = (s.key(), gate.header.seq);
            if gate.header.epoch != head.epoch || head.epoch != EPOCH || seq != head.next() {
                return Err(self.fenced(s).await);
            }
            let chunks = pack_chunks(&gate.chunks);
            let spilled = self
                .spills(gate.bytes.len(), chunks.len())
                .map_err(GateError::Backend)?;
            let gate_bytes: Arc<[u8]> = Arc::from(gate.bytes.as_slice());
            let chunks: Arc<[u8]> = Arc::from(chunks);
            let check = check(&gate.bytes)
                .ok_or_else(|| GateError::Backend(invalid("a gate is shorter than its check")))?;
            let acked = sim::mutated(Mutation::ShardAcksBeforeFlush);
            let batch = loop {
                self.warm().await.map_err(GateError::Backend)?;
                let queued = self.state.modify(|st| {
                    let batch = st.batch;
                    let Loaded::Warm(w) = &mut st.loaded else {
                        return Err(None);
                    };
                    let tip = w.tips.get(&key).copied().unwrap_or_default();
                    if w.pending.contains_key(&key)
                        || w.flying.contains(&key)
                        || tip.last != head.last
                    {
                        return Err(Some(tip.head()));
                    }
                    let root = if gate.header.kind == Kind::Compaction {
                        seq
                    } else {
                        tip.root
                    };
                    w.pending.insert(
                        key,
                        Frame {
                            check,
                            chunks: Arc::clone(&chunks),
                            gate: Arc::clone(&gate_bytes),
                            root,
                            seq,
                            spilled,
                        },
                    );
                    if !acked {
                        let waiting = st.waiters.get(&batch).copied().unwrap_or_default();
                        st.waiters.insert(batch, waiting + 1);
                    }
                    Ok(batch)
                });
                match queued {
                    Ok(batch) => break batch,
                    Err(Some(h)) => return Err(GateError::Fenced { head: h }),
                    Err(None) => {}
                }
            };
            let next = head.after(gate.header.kind, seq);
            if acked {
                return Ok(next);
            }
            loop {
                let notified = self.flushed.notified();
                let outcome = self.state.modify(|st| {
                    let out = *st.outcomes.get(&batch).ok_or(())?;
                    let left = st.waiters.get(&batch).copied().unwrap_or_default();
                    if left <= 1 {
                        st.waiters.remove(&batch);
                        st.outcomes.remove(&batch);
                    } else {
                        st.waiters.insert(batch, left - 1);
                    }
                    Ok(out)
                });
                match outcome {
                    Ok(Outcome::Landed) => return Ok(next),
                    Ok(Outcome::Lost) => return Err(GateError::Uncertain),
                    Err(()) => notified.await,
                }
            }
        })
    }

    fn live<'a>(
        &'a self,
        s: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(self.live_after(s, 0, sink))
    }

    fn live_after<'a>(
        &'a self,
        s: &'a Session,
        a: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(self.live_after(s, a, sink))
    }

    fn chunks<'a>(
        &'a self,
        s: &'a Session,
        keys: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if keys.is_empty() {
                return Ok(());
            }
            let key = s.key();
            let tip = self
                .durable(key)
                .await?
                .ok_or_else(|| StoreError::NotCommitted("a chunk row is missing".to_owned()))?;
            let (seqs, list) = seq_json_list(keys);
            let packed = loop {
                let (segments, layout, _) = self.view(key).await?;
                match self.chunks_read(key, tip, &seqs, &list, &segments).await {
                    Err(_) if self.layout() != layout => {}
                    read => break read?,
                }
            };
            let mut gates = BTreeMap::new();
            for (seq, bytes) in &packed {
                gates.insert(
                    *seq,
                    unpack_chunks(bytes)
                        .and_then(GateChunks::open)
                        .map_err(|e| invalid(e.to_string()))?,
                );
            }
            for c in keys {
                let (hash, body) = gates
                    .get(&c.seq)
                    .and_then(|g| g.get(usize::try_from(c.ord).ok()?))
                    .ok_or_else(|| StoreError::NotCommitted("a chunk row is missing".to_owned()))?;
                if hash != c.hash {
                    return Err(invalid("a chunk row holds another hash"));
                }
                sink.chunk(*c, body)?;
            }
            Ok(())
        })
    }

    fn template<'a>(&'a self, d: &'a Hash) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(self.read_one_blob("mws_template", d, "mws_template answered more than one row"))
    }

    fn put_template<'a>(
        &'a self,
        d: &'a Hash,
        b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.exec(
                SqlAccess::Write,
                "mws_put_template",
                &[q(sql_stmts(self.rows).put_template, [Bytes(d), Bytes(b)])],
            )
            .await
        })
    }
}
