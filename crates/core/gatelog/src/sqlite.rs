use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;

use nanocode_durability_core::{
    Settle, Sql, SqlAccess, SqlParam, SqlQuery, SqlSink, SqlStatement, StoreError,
};

use crate::delta::{Undelta, is_delta, keyframe_floor};
use crate::dictionary::Level;
use crate::sim::{self, Mutation};
use crate::sql::{
    Rows, SqlGates, deliver_undone, invalid, map_gate_write_err, present, q, seq_json_list, signed,
    snapshot_suffix, unhex, unsigned,
};
use crate::store::{
    CELLS_PREFIX, ChunkKey, ChunkSink, GateError, Head, JOURNAL_CELLS_SESSION_PREFIX, LiveSink,
    OpenedLive, RECORD_END, RECORD_PREFIX, Resolution, STORED_CELLS_SESSION_PREFIX, Session,
    SnapshotRows, SnapshotSink, Tip, cells_key, check, record_id, record_key, resolve,
    snapshot_chunks_range, snapshot_key, snapshot_rows_range,
};
use crate::wire::{
    CHECK_BYTES, Encoded, GateChunks, Hash, Kind, open_template, pack_chunks, seal_template,
    unpack_chunks,
};

macro_rules! carried_root {
    () => {
        "coalesce((SELECT t.root FROM mws_gate t WHERE t.id >= m.slot * CAST(?2 AS INTEGER) AND t.id < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY t.id DESC LIMIT 1), m.root)"
    };
}

pub(crate) const CREATE_SPILL: &str = "CREATE TABLE IF NOT EXISTS mws_spill (gate INTEGER NOT NULL, piece INTEGER NOT NULL, body BLOB NOT NULL, PRIMARY KEY (gate, piece)) WITHOUT ROWID";
const SPILL_PRESENT: &str =
    "SELECT CAST(count(*) AS TEXT) FROM sqlite_master WHERE type = 'table' AND name = 'mws_spill'";
const ROOT_PRESENT: &str = "SELECT CAST(count(*) AS TEXT) FROM sqlite_master WHERE type = 'table' AND name = 'mws_gate' AND instr(sql, ' root INTEGER') > 0";
const ADD_ROOT: &str = "ALTER TABLE mws_gate ADD COLUMN root INTEGER";

pub(crate) async fn carry_roots<H: Sql + ?Sized>(host: &H) -> Result<(), StoreError> {
    let present = || async {
        let probe = [SqlStatement {
            sql: ROOT_PRESENT,
            params: Vec::new(),
        }];
        let rows = host.run(SqlAccess::Read, "mws_root_column", &probe).await?;
        Ok::<bool, StoreError>(
            rows.first()
                .and_then(|r| r.first())
                .and_then(|r| r.first())
                .and_then(Option::as_deref)
                .is_some_and(|c| c != "0"),
        )
    };
    if present().await? {
        return Ok(());
    }
    let add = [SqlStatement {
        sql: ADD_ROOT,
        params: Vec::new(),
    }];
    if let Err(error) = host.run(SqlAccess::Schema, "mws_root_column", &add).await
        && !present().await?
    {
        return Err(error);
    }
    Ok(())
}

pub(crate) const LAZY_SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS mws_root (session INTEGER PRIMARY KEY, slot INTEGER NOT NULL, root INTEGER NOT NULL, id TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS mws_gate (id INTEGER PRIMARY KEY, body BLOB NOT NULL, chunks BLOB)",
    "CREATE TABLE IF NOT EXISTS mws_template (digest BLOB PRIMARY KEY, body BLOB NOT NULL)",
];

pub(crate) const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS mws_root (session INTEGER PRIMARY KEY, slot INTEGER NOT NULL, root INTEGER NOT NULL, id TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS mws_gate (id INTEGER PRIMARY KEY, body BLOB NOT NULL, chunks BLOB)",
    "CREATE TABLE IF NOT EXISTS mws_spill (gate INTEGER NOT NULL, piece INTEGER NOT NULL, body BLOB NOT NULL, PRIMARY KEY (gate, piece)) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS mws_template (digest BLOB PRIMARY KEY, body BLOB NOT NULL) WITHOUT ROWID",
];

const ENROL: &str = "INSERT INTO mws_root (session, slot, root, id) VALUES (CAST(?1 AS INTEGER), (SELECT coalesce(max(slot), 0) + 1 FROM mws_root), 0, ?2) ON CONFLICT (session) DO NOTHING";
const ENROL_RETURNING: &str = "INSERT INTO mws_root (session, slot, root, id) VALUES (CAST(?1 AS INTEGER), (SELECT coalesce(max(slot), 0) + 1 FROM mws_root), 0, ?2) ON CONFLICT (session) DO NOTHING RETURNING CAST(slot AS TEXT)";

macro_rules! forget_range {
    ($table:literal, $column:literal) => {
        concat!(
            "DELETE FROM ", $table, " WHERE ", $column,
            " >= (SELECT slot * CAST(?3 AS INTEGER) FROM mws_root WHERE session = CAST(?1 AS INTEGER) AND id = ?2)",
            " AND ", $column,
            " < (SELECT (slot + 1) * CAST(?3 AS INTEGER) FROM mws_root WHERE session = CAST(?1 AS INTEGER) AND id = ?2)"
        )
    };
}

const FORGET_GATES: &str = forget_range!("mws_gate", "id");
const FORGET_SPILL: &str = forget_range!("mws_spill", "gate");
const FORGET_ROOT: &str = "DELETE FROM mws_root WHERE session = CAST(?1 AS INTEGER) AND id = ?2";

macro_rules! forget_journals {
    ($args:literal) => {
        concat!(
            "WITH args(lo,hi,id,head) AS (VALUES ", $args, "), lanes AS (",
            "SELECT digest, substr(digest,length(lo)+1) AS lane FROM args JOIN mws_template ",
            "ON digest >= lo AND digest < hi WHERE EXISTS (SELECT 1 FROM mws_template WHERE digest = head)",
            "), offsets AS (SELECT digest, substr(lane,instr(lane,x'00')+1) AS tail FROM lanes ",
            "WHERE instr(lane,x'00') > 0) DELETE FROM mws_template WHERE digest IN (",
            "SELECT digest FROM offsets CROSS JOIN args WHERE instr(tail,x'00') > 0 ",
            "AND substr(tail,instr(tail,x'00')+1) = id)"
        )
    };
}

const CHANGES: &str = "SELECT CAST(changes() AS TEXT)";
pub const RETIRED_GATE_BYTES: i64 = 4096;

const RETIRE_SPILLED: &str = concat!(
    "DELETE FROM mws_gate WHERE id IN (SELECT s.gate FROM mws_root m CROSS JOIN mws_spill s JOIN mws_gate g ON g.id = s.gate WHERE m.session = CAST(?1 AS INTEGER) AND s.gate >= m.slot * CAST(?2 AS INTEGER) + CAST(?3 AS INTEGER) AND s.gate < m.slot * CAST(?2 AS INTEGER) + ",
    carried_root!(),
    " GROUP BY s.gate HAVING max(length(g.body) + coalesce(length(g.chunks), 0)) + sum(length(s.body)) >= CAST(?4 AS INTEGER) * (count(*) + 1))"
);
const RETIRE_SPILL: &str = concat!(
    "DELETE FROM mws_spill WHERE gate >= (SELECT slot * CAST(?2 AS INTEGER) + CAST(?3 AS INTEGER) FROM mws_root WHERE session = CAST(?1 AS INTEGER)) AND gate < (SELECT m.slot * CAST(?2 AS INTEGER) + ",
    carried_root!(),
    " FROM mws_root m WHERE m.session = CAST(?1 AS INTEGER)) AND NOT EXISTS (SELECT 1 FROM mws_gate g WHERE g.id = mws_spill.gate)"
);
const RETIRE_GATES: &str = concat!(
    "DELETE FROM mws_gate WHERE id >= (SELECT slot * CAST(?2 AS INTEGER) + CAST(?3 AS INTEGER) FROM mws_root WHERE session = CAST(?1 AS INTEGER)) AND id < (SELECT m.slot * CAST(?2 AS INTEGER) + ",
    carried_root!(),
    " FROM mws_root m WHERE m.session = CAST(?1 AS INTEGER)) AND length(body) + coalesce(length(chunks), 0) >= CAST(?4 AS INTEGER) AND NOT EXISTS (SELECT 1 FROM mws_spill s WHERE s.gate = mws_gate.id)"
);
const RETIRE_SPILLED_BELOW: &str = "DELETE FROM mws_gate WHERE id IN (SELECT s.gate FROM mws_spill s JOIN mws_gate g ON g.id = s.gate WHERE s.gate >= CAST(?1 AS INTEGER) AND s.gate < CAST(?2 AS INTEGER) GROUP BY s.gate HAVING max(length(g.body) + coalesce(length(g.chunks), 0)) + sum(length(s.body)) >= CAST(?3 AS INTEGER) * (count(*) + 1))";
const RETIRE_SPILL_BELOW: &str = "DELETE FROM mws_spill WHERE gate >= CAST(?1 AS INTEGER) AND gate < CAST(?2 AS INTEGER) AND NOT EXISTS (SELECT 1 FROM mws_gate g WHERE g.id = mws_spill.gate)";
const RETIRE_GATES_BELOW: &str = "DELETE FROM mws_gate WHERE id >= CAST(?1 AS INTEGER) AND id < CAST(?2 AS INTEGER) AND length(body) + coalesce(length(chunks), 0) >= CAST(?3 AS INTEGER) AND NOT EXISTS (SELECT 1 FROM mws_spill s WHERE s.gate = mws_gate.id)";

fn retired<'a>(key: i64, from: u64, root: Option<i64>) -> impl Iterator<Item = SqlQuery<'a>> {
    let kept = sim::mutated(Mutation::CompactionRowsKept);
    let from = i64::try_from(from).unwrap_or(i64::MAX);
    let stmts = match root {
        Some(id) => {
            let at = id - (id & (SPAN - 1)) + from;
            [
                (RETIRE_SPILLED_BELOW, vec![at, id, RETIRED_GATE_BYTES]),
                (RETIRE_SPILL_BELOW, vec![at, id]),
                (RETIRE_GATES_BELOW, vec![at, id, RETIRED_GATE_BYTES]),
            ]
        }
        None => [
            (RETIRE_SPILLED, vec![key, SPAN, from, RETIRED_GATE_BYTES]),
            (RETIRE_SPILL, vec![key, SPAN, from]),
            (RETIRE_GATES, vec![key, SPAN, from, RETIRED_GATE_BYTES]),
        ],
    };
    stmts
        .into_iter()
        .filter(move |_| !kept)
        .map(|(sql, p)| q(sql, p.into_iter().map(SqlParam::Int).collect::<Vec<_>>()))
}

enum Again {
    No,
    Chain,
    Root(u64),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Statements {
    chunked: &'static str,
    gate: &'static str,
    head: &'static str,
    live: &'static str,
    live_if_no_snap: &'static str,
    live_if_no_snap_chunks: &'static str,
    live_after: &'static str,
    live_range: &'static str,
    live_tip: &'static str,
    pub(crate) put_template: &'static str,
    put_record: &'static str,
    pub(crate) put_snapshot: &'static str,
    forget_metadata: &'static str,
    forget_journals: &'static str,
    pub(crate) drop_record: &'static str,
    pub(crate) drop_records: &'static str,
    pub(crate) records: &'static str,
    records_page: &'static str,
    sole_gate: &'static str,
    sole_spill: &'static str,
    spill: &'static str,
    spilled: &'static str,
    spilled_live: &'static str,
    pub(crate) template: &'static str,
    pub(crate) per_byte: u64,
}

pub(crate) const HEX: Statements = Statements {
    chunked: "SELECT CAST(g.id - m.slot * CAST(?2 AS INTEGER) AS TEXT), hex(g.chunks) FROM mws_root m CROSS JOIN json_each(?3) j CROSS JOIN mws_gate g WHERE m.session = CAST(?1 AS INTEGER) AND g.id = m.slot * CAST(?2 AS INTEGER) + j.value AND g.chunks IS NOT NULL ORDER BY g.id",
    gate: "INSERT INTO mws_gate (id, body, chunks, root) SELECT m.slot * CAST(?2 AS INTEGER) + CAST(?3 AS INTEGER), unhex(?4), nullif(unhex(?5), x''), CAST(?6 AS INTEGER) FROM mws_root m WHERE m.session = CAST(?1 AS INTEGER) AND coalesce((SELECT g.id FROM mws_gate g WHERE g.id >= m.slot * CAST(?2 AS INTEGER) AND g.id < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY g.id DESC LIMIT 1), m.slot * CAST(?2 AS INTEGER)) = m.slot * CAST(?2 AS INTEGER) + CAST(?3 AS INTEGER) - 1 RETURNING CAST(id AS TEXT)",
    head: "SELECT CAST(coalesce(g.root, m.root) AS TEXT), CAST(coalesce(g.id - m.slot * CAST(?2 AS INTEGER), 0) AS TEXT), hex(substr(g.body, CAST(?3 AS INTEGER))), m.id, CAST(m.slot AS TEXT) FROM mws_root m LEFT JOIN mws_gate g ON g.id = (SELECT g2.id FROM mws_gate g2 WHERE g2.id >= m.slot * CAST(?2 AS INTEGER) AND g2.id < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY g2.id DESC LIMIT 1) WHERE m.session = CAST(?1 AS INTEGER)",
    live: concat!(
        "SELECT CAST(g.id - m.slot * CAST(?2 AS INTEGER) AS TEXT), hex(g.body) FROM mws_root m CROSS JOIN mws_gate g WHERE m.session = CAST(?1 AS INTEGER) AND g.id >= m.slot * CAST(?2 AS INTEGER) + max(",
        carried_root!(),
        ", 1) AND g.id < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY g.id"
    ),
    live_if_no_snap: concat!(
        "SELECT CAST(g.id - m.slot * CAST(?2 AS INTEGER) AS TEXT), hex(g.body) FROM mws_root m CROSS JOIN mws_gate g WHERE m.session = CAST(?1 AS INTEGER) AND NOT EXISTS (SELECT 1 FROM mws_template WHERE digest = unhex(?3)) AND g.id >= m.slot * CAST(?2 AS INTEGER) + max(",
        carried_root!(),
        ", 1) AND g.id < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY g.id"
    ),
    live_if_no_snap_chunks: concat!(
        "SELECT CAST(g.id - m.slot * CAST(?2 AS INTEGER) AS TEXT), hex(g.body), hex(g.chunks) FROM mws_root m CROSS JOIN mws_gate g WHERE m.session = CAST(?1 AS INTEGER) AND NOT EXISTS (SELECT 1 FROM mws_template WHERE digest = unhex(?3)) AND g.id >= m.slot * CAST(?2 AS INTEGER) + max(",
        carried_root!(),
        ", 1) AND g.id < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY g.id"
    ),
    live_after: concat!(
        "SELECT CAST(g.id - m.slot * CAST(?2 AS INTEGER) AS TEXT), hex(g.body) FROM mws_root m CROSS JOIN mws_gate g WHERE m.session = CAST(?1 AS INTEGER) AND g.id >= m.slot * CAST(?2 AS INTEGER) + max(",
        carried_root!(),
        ", CAST(?3 AS INTEGER) + 1) AND g.id < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY g.id"
    ),
    live_range: concat!(
        "SELECT CAST(g.id - m.slot * CAST(?2 AS INTEGER) AS TEXT), hex(g.body) FROM mws_root m CROSS JOIN mws_gate g WHERE m.session = CAST(?1 AS INTEGER) AND g.id >= m.slot * CAST(?2 AS INTEGER) + max(",
        carried_root!(),
        ", CAST(?3 AS INTEGER) + 1) AND g.id <= m.slot * CAST(?2 AS INTEGER) + CAST(?4 AS INTEGER) ORDER BY g.id"
    ),
    live_tip: concat!(
        "SELECT CAST(g.id - m.slot * CAST(?2 AS INTEGER) AS TEXT), hex(g.body) FROM mws_root m CROSS JOIN mws_gate g WHERE m.session = CAST(?1 AS INTEGER) AND g.id >= m.slot * CAST(?2 AS INTEGER) + max(",
        carried_root!(),
        ", 1) AND g.id < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY g.id DESC LIMIT 1"
    ),
    put_template: "INSERT INTO mws_template (digest, body) VALUES (unhex(?1), unhex(?2)) ON CONFLICT (digest) DO NOTHING",
    put_record: "INSERT INTO mws_template (digest, body) VALUES (unhex(?1), unhex(?2)) ON CONFLICT (digest) DO UPDATE SET body = excluded.body",
    put_snapshot: "INSERT OR REPLACE INTO mws_template (digest, body) VALUES (unhex(?1), unhex(?2))",
    forget_metadata: "DELETE FROM mws_template WHERE digest IN (unhex(?1), unhex(?2)) OR (digest >= unhex(?3) AND digest < unhex(?4)) OR (digest >= unhex(?5) AND digest < unhex(?6))",
    forget_journals: forget_journals!("(unhex(?1), unhex(?2), unhex(?3), unhex(?4))"),
    drop_record: "DELETE FROM mws_template WHERE digest = unhex(?1)",
    drop_records: "DELETE FROM mws_template WHERE digest >= unhex(?1) AND digest < unhex(?2)",
    records: "SELECT hex(digest), hex(body) FROM mws_template WHERE digest >= unhex(?1) AND digest < unhex(?2) ORDER BY digest",
    records_page: "SELECT hex(digest), hex(body) FROM mws_template WHERE digest >= unhex(?1) AND digest < unhex(?2) ORDER BY digest LIMIT CAST(?3 AS INTEGER)",
    sole_gate: "INSERT INTO mws_gate (id, body, chunks, root) VALUES (CAST(?1 AS INTEGER), CASE WHEN EXISTS (SELECT 1 FROM mws_gate WHERE id > CAST(?1 AS INTEGER) AND id < (CAST(?1 AS INTEGER) / 4294967296 + 1) * 4294967296) THEN NULL ELSE unhex(?2) END, nullif(unhex(?3), x''), CAST(?4 AS INTEGER))",
    sole_spill: "INSERT INTO mws_spill (gate, piece, body) VALUES (CAST(?1 AS INTEGER), CAST(?2 AS INTEGER), unhex(?3))",
    spill: "INSERT INTO mws_spill (gate, piece, body) SELECT m.slot * CAST(?2 AS INTEGER) + CAST(?3 AS INTEGER), CAST(?4 AS INTEGER), unhex(?5) FROM mws_root m WHERE m.session = CAST(?1 AS INTEGER) AND coalesce((SELECT g.id FROM mws_gate g WHERE g.id >= m.slot * CAST(?2 AS INTEGER) AND g.id < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY g.id DESC LIMIT 1), m.slot * CAST(?2 AS INTEGER)) = m.slot * CAST(?2 AS INTEGER) + CAST(?3 AS INTEGER) - 1",
    spilled: "SELECT CAST(s.gate - m.slot * CAST(?2 AS INTEGER) AS TEXT), hex(s.body) FROM mws_root m CROSS JOIN json_each(?3) j CROSS JOIN mws_spill s WHERE m.session = CAST(?1 AS INTEGER) AND s.gate = m.slot * CAST(?2 AS INTEGER) + j.value ORDER BY s.gate, s.piece",
    spilled_live: concat!(
        "SELECT CAST(s.gate - m.slot * CAST(?2 AS INTEGER) AS TEXT), hex(s.body) FROM mws_root m CROSS JOIN mws_spill s WHERE m.session = CAST(?1 AS INTEGER) AND NOT EXISTS (SELECT 1 FROM mws_template WHERE digest = unhex(?3)) AND s.gate >= m.slot * CAST(?2 AS INTEGER) + max(",
        carried_root!(),
        ", 1) AND s.gate < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY s.gate, s.piece"
    ),
    template: "SELECT hex(body) FROM mws_template WHERE digest = unhex(?1)",
    per_byte: HEX_DIGITS,
};

pub(crate) const RAW: Statements = Statements {
    chunked: "SELECT CAST(g.id - m.slot * CAST(?2 AS INTEGER) AS TEXT), g.chunks FROM mws_root m CROSS JOIN json_each(?3) j CROSS JOIN mws_gate g WHERE m.session = CAST(?1 AS INTEGER) AND g.id = m.slot * CAST(?2 AS INTEGER) + j.value AND g.chunks IS NOT NULL ORDER BY g.id",
    gate: "INSERT INTO mws_gate (id, body, chunks, root) SELECT m.slot * CAST(?2 AS INTEGER) + CAST(?3 AS INTEGER), ?4, nullif(?5, x''), CAST(?6 AS INTEGER) FROM mws_root m WHERE m.session = CAST(?1 AS INTEGER) AND coalesce((SELECT g.id FROM mws_gate g WHERE g.id >= m.slot * CAST(?2 AS INTEGER) AND g.id < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY g.id DESC LIMIT 1), m.slot * CAST(?2 AS INTEGER)) = m.slot * CAST(?2 AS INTEGER) + CAST(?3 AS INTEGER) - 1 RETURNING CAST(id AS TEXT)",
    head: "SELECT CAST(coalesce(g.root, m.root) AS TEXT), CAST(coalesce(g.id - m.slot * CAST(?2 AS INTEGER), 0) AS TEXT), substr(g.body, CAST(?3 AS INTEGER)), m.id, CAST(m.slot AS TEXT) FROM mws_root m LEFT JOIN mws_gate g ON g.id = (SELECT g2.id FROM mws_gate g2 WHERE g2.id >= m.slot * CAST(?2 AS INTEGER) AND g2.id < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY g2.id DESC LIMIT 1) WHERE m.session = CAST(?1 AS INTEGER)",
    live: concat!(
        "SELECT CAST(g.id - m.slot * CAST(?2 AS INTEGER) AS TEXT), g.body FROM mws_root m CROSS JOIN mws_gate g WHERE m.session = CAST(?1 AS INTEGER) AND g.id >= m.slot * CAST(?2 AS INTEGER) + max(",
        carried_root!(),
        ", 1) AND g.id < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY g.id"
    ),
    live_if_no_snap: concat!(
        "SELECT CAST(g.id - m.slot * CAST(?2 AS INTEGER) AS TEXT), g.body FROM mws_root m CROSS JOIN mws_gate g WHERE m.session = CAST(?1 AS INTEGER) AND NOT EXISTS (SELECT 1 FROM mws_template WHERE digest = ?3) AND g.id >= m.slot * CAST(?2 AS INTEGER) + max(",
        carried_root!(),
        ", 1) AND g.id < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY g.id"
    ),
    live_if_no_snap_chunks: concat!(
        "SELECT CAST(g.id - m.slot * CAST(?2 AS INTEGER) AS TEXT), g.body, g.chunks FROM mws_root m CROSS JOIN mws_gate g WHERE m.session = CAST(?1 AS INTEGER) AND NOT EXISTS (SELECT 1 FROM mws_template WHERE digest = ?3) AND g.id >= m.slot * CAST(?2 AS INTEGER) + max(",
        carried_root!(),
        ", 1) AND g.id < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY g.id"
    ),
    live_after: concat!(
        "SELECT CAST(g.id - m.slot * CAST(?2 AS INTEGER) AS TEXT), g.body FROM mws_root m CROSS JOIN mws_gate g WHERE m.session = CAST(?1 AS INTEGER) AND g.id >= m.slot * CAST(?2 AS INTEGER) + max(",
        carried_root!(),
        ", CAST(?3 AS INTEGER) + 1) AND g.id < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY g.id"
    ),
    live_range: concat!(
        "SELECT CAST(g.id - m.slot * CAST(?2 AS INTEGER) AS TEXT), g.body FROM mws_root m CROSS JOIN mws_gate g WHERE m.session = CAST(?1 AS INTEGER) AND g.id >= m.slot * CAST(?2 AS INTEGER) + max(",
        carried_root!(),
        ", CAST(?3 AS INTEGER) + 1) AND g.id <= m.slot * CAST(?2 AS INTEGER) + CAST(?4 AS INTEGER) ORDER BY g.id"
    ),
    live_tip: concat!(
        "SELECT CAST(g.id - m.slot * CAST(?2 AS INTEGER) AS TEXT), g.body FROM mws_root m CROSS JOIN mws_gate g WHERE m.session = CAST(?1 AS INTEGER) AND g.id >= m.slot * CAST(?2 AS INTEGER) + max(",
        carried_root!(),
        ", 1) AND g.id < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY g.id DESC LIMIT 1"
    ),
    put_template: "INSERT INTO mws_template (digest, body) VALUES (?1, ?2) ON CONFLICT (digest) DO NOTHING",
    put_record: "INSERT INTO mws_template (digest, body) VALUES (?1, ?2) ON CONFLICT (digest) DO UPDATE SET body = excluded.body",
    put_snapshot: "INSERT OR REPLACE INTO mws_template (digest, body) VALUES (?1, ?2)",
    forget_metadata: "DELETE FROM mws_template WHERE digest IN (?1, ?2) OR (digest >= ?3 AND digest < ?4) OR (digest >= ?5 AND digest < ?6)",
    forget_journals: forget_journals!("(?1, ?2, ?3, ?4)"),
    drop_record: "DELETE FROM mws_template WHERE digest = ?1",
    drop_records: "DELETE FROM mws_template WHERE digest >= ?1 AND digest < ?2",
    records: "SELECT digest, body FROM mws_template WHERE digest >= ?1 AND digest < ?2 ORDER BY digest",
    records_page: "SELECT digest, body FROM mws_template WHERE digest >= ?1 AND digest < ?2 ORDER BY digest LIMIT CAST(?3 AS INTEGER)",
    sole_gate: "INSERT INTO mws_gate (id, body, chunks, root) VALUES (CAST(?1 AS INTEGER), CASE WHEN EXISTS (SELECT 1 FROM mws_gate WHERE id > CAST(?1 AS INTEGER) AND id < (CAST(?1 AS INTEGER) / 4294967296 + 1) * 4294967296) THEN NULL ELSE ?2 END, nullif(?3, x''), CAST(?4 AS INTEGER))",
    sole_spill: "INSERT INTO mws_spill (gate, piece, body) VALUES (CAST(?1 AS INTEGER), CAST(?2 AS INTEGER), ?3)",
    spill: "INSERT INTO mws_spill (gate, piece, body) SELECT m.slot * CAST(?2 AS INTEGER) + CAST(?3 AS INTEGER), CAST(?4 AS INTEGER), ?5 FROM mws_root m WHERE m.session = CAST(?1 AS INTEGER) AND coalesce((SELECT g.id FROM mws_gate g WHERE g.id >= m.slot * CAST(?2 AS INTEGER) AND g.id < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY g.id DESC LIMIT 1), m.slot * CAST(?2 AS INTEGER)) = m.slot * CAST(?2 AS INTEGER) + CAST(?3 AS INTEGER) - 1",
    spilled: "SELECT CAST(s.gate - m.slot * CAST(?2 AS INTEGER) AS TEXT), s.body FROM mws_root m CROSS JOIN json_each(?3) j CROSS JOIN mws_spill s WHERE m.session = CAST(?1 AS INTEGER) AND s.gate = m.slot * CAST(?2 AS INTEGER) + j.value ORDER BY s.gate, s.piece",
    spilled_live: concat!(
        "SELECT CAST(s.gate - m.slot * CAST(?2 AS INTEGER) AS TEXT), s.body FROM mws_root m CROSS JOIN mws_spill s WHERE m.session = CAST(?1 AS INTEGER) AND NOT EXISTS (SELECT 1 FROM mws_template WHERE digest = ?3) AND s.gate >= m.slot * CAST(?2 AS INTEGER) + max(",
        carried_root!(),
        ", 1) AND s.gate < (m.slot + 1) * CAST(?2 AS INTEGER) ORDER BY s.gate, s.piece"
    ),
    template: "SELECT body FROM mws_template WHERE digest = ?1",
    per_byte: 1,
};

const _: () = assert!(crate::delta::DELTA_MARK == 0x44 && crate::delta::DELTA_WINDOW_MARK == 0x45);

const SEQ_BITS: u32 = u32::BITS;
const SESSION_TIPS_SQLITE: &str = "SELECT m.id, CAST(coalesce((SELECT g.id - m.slot * CAST(?1 AS INTEGER) FROM mws_gate g WHERE g.id >= m.slot * CAST(?1 AS INTEGER) AND g.id < (m.slot + 1) * CAST(?1 AS INTEGER) ORDER BY g.id DESC LIMIT 1), 0) AS TEXT) FROM mws_root m ORDER BY m.id";
const SPAN: i64 = 1 << SEQ_BITS;
const SEQ_MAX: u64 = (1 << SEQ_BITS) - 1;
const EPOCH: u64 = 1;
const HEX_DIGITS: u64 = 2;
const TAIL: i64 = -(CHECK_BYTES as i64);
const SNAPSHOT_PAGE_ROWS: i64 = 16;
const SNAPSHOT_ROW_PAGE_ROWS: i64 = 4;
const SNAPSHOT_WRITE_BATCH_BYTES: usize = 4 * 1024 * 1024;

fn parse_i64(bytes: &[u8]) -> Option<i64> {
    if bytes.starts_with(b"+") {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

type DecodedChunks = Vec<(u64, Vec<(Hash, Vec<u8>)>)>;

fn decode_chunk_items(
    items: impl IntoIterator<Item = (u64, Vec<u8>)>,
    tolerant: bool,
) -> Result<DecodedChunks, StoreError> {
    let mut out = Vec::new();
    for (seq, bytes) in items {
        match unpack_chunks(&bytes).and_then(GateChunks::open) {
            Ok(opened) => out.push((seq, opened.into_owned_chunks())),
            Err(_) if tolerant => {}
            Err(error) => return Err(invalid(error.to_string())),
        }
    }
    Ok(out)
}

fn decode_packed_chunks(
    packed: BTreeMap<u64, Vec<u8>>,
    tolerant: bool,
) -> Result<BTreeMap<u64, Vec<(Hash, Vec<u8>)>>, StoreError> {
    #[cfg(not(target_family = "wasm"))]
    if packed.len() >= 16 {
        let workers = std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .min(8)
            .min(packed.len());
        if workers > 1 {
            let mut buckets: Vec<Vec<(u64, Vec<u8>)>> = (0..workers)
                .map(|_| Vec::with_capacity(packed.len().div_ceil(workers)))
                .collect();
            for (index, item) in packed.into_iter().enumerate() {
                buckets[index % workers].push(item);
            }
            let mut parts: Vec<Result<DecodedChunks, StoreError>> = Vec::with_capacity(workers);
            std::thread::scope(|scope| {
                let handles: Vec<_> = buckets
                    .into_iter()
                    .filter(|b| !b.is_empty())
                    .map(|b| scope.spawn(move || decode_chunk_items(b, tolerant)))
                    .collect();
                for h in handles {
                    parts.push(h.join().expect("sqlite chunk unpack worker panicked"));
                }
            });
            let mut gates = BTreeMap::new();
            for part in parts {
                gates.extend(part?);
            }
            return Ok(gates);
        }
    }
    Ok(decode_chunk_items(packed, tolerant)?.into_iter().collect())
}

pub(crate) fn int(columns: &[Option<&[u8]>], at: usize) -> Result<i64, StoreError> {
    parse_i64(present(columns, at)?)
        .ok_or_else(|| invalid(format!("a mws row's column {at} is not an integer")))
}

pub(crate) fn blob<'c>(
    rows: Rows,
    columns: &[Option<&'c [u8]>],
    at: usize,
) -> Result<Cow<'c, [u8]>, StoreError> {
    let bytes = present(columns, at)?;
    match rows {
        Rows::Text => unhex(bytes).map(Cow::Owned),
        Rows::Binary => Ok(Cow::Borrowed(bytes)),
    }
}

struct ForgetMetadata {
    record: Vec<u8>,
    cells: Vec<u8>,
    snap: Vec<u8>,
    snap_end: Vec<u8>,
    stored: Vec<u8>,
    stored_end: Vec<u8>,
    journal: Vec<u8>,
    journal_end: Vec<u8>,
}

impl ForgetMetadata {
    fn new(session: &Session) -> Self {
        let (snap, snap_end) = snapshot_rows_range(session);
        let stored = [
            CELLS_PREFIX,
            STORED_CELLS_SESSION_PREFIX.as_bytes(),
            session.id().as_bytes(),
        ]
        .concat();
        let stored_end = [stored.as_slice(), &[1]].concat();
        let prefix = JOURNAL_CELLS_SESSION_PREFIX.as_bytes();
        Self {
            record: record_key(session),
            cells: cells_key(session),
            snap,
            snap_end,
            stored,
            stored_end,
            journal: [CELLS_PREFIX, prefix].concat(),
            journal_end: [CELLS_PREFIX, &prefix[..prefix.len() - 1], &[1]].concat(),
        }
    }

    fn delete(&self, rows: Rows) -> SqlQuery<'_> {
        q(
            statements(rows).forget_metadata,
            [
                &self.record,
                &self.cells,
                &self.snap,
                &self.snap_end,
                &self.stored,
                &self.stored_end,
            ]
            .into_iter()
            .map(|k| SqlParam::Bytes(k))
            .collect::<Vec<_>>(),
        )
    }

    fn journals<'a>(&'a self, rows: Rows, session: &'a Session) -> SqlQuery<'a> {
        q(
            statements(rows).forget_journals,
            vec![
                SqlParam::Bytes(&self.journal),
                SqlParam::Bytes(&self.journal_end),
                SqlParam::Bytes(session.id().as_bytes()),
                SqlParam::Bytes(&self.cells),
            ],
        )
    }
}

pub(crate) struct SnapshotSql {
    pub(crate) put: &'static str,
    pub(crate) drop_one: &'static str,
    pub(crate) drop_range: &'static str,
}

pub(crate) struct SnapshotKeys {
    key: Vec<u8>,
    start: Vec<u8>,
    end: Vec<u8>,
    dropped: Vec<Vec<u8>>,
    rows: Vec<Vec<u8>>,
}

impl SnapshotKeys {
    pub(crate) fn new(session: &Session, write: &SnapshotRows<'_>) -> Self {
        let key = snapshot_key(session);
        let (start, end) = snapshot_chunks_range(session);
        let dropped = write
            .dropped
            .iter()
            .map(|s| [key.as_slice(), s].concat())
            .collect();
        let rows = write
            .rows
            .iter()
            .map(|(s, _)| [key.as_slice(), s].concat())
            .collect();
        Self {
            key,
            start,
            end,
            dropped,
            rows,
        }
    }

    pub(crate) fn key(&self) -> &[u8] {
        &self.key
    }

    pub(crate) fn queries<'q>(
        &'q self,
        write: SnapshotRows<'q>,
        bodies: &'q [Cow<'q, [u8]>],
        sql: &SnapshotSql,
    ) -> Vec<SqlQuery<'q>> {
        let mut queries = Vec::with_capacity(2 + self.dropped.len() + bodies.len());
        if write.cleared {
            queries.push(q(
                sql.drop_range,
                vec![SqlParam::Bytes(&self.start), SqlParam::Bytes(&self.end)],
            ));
        }
        queries.extend(
            self.dropped
                .iter()
                .map(|k| q(sql.drop_one, vec![SqlParam::Bytes(k)])),
        );
        queries.push(q(
            sql.put,
            vec![SqlParam::Bytes(&self.key), SqlParam::Bytes(write.head)],
        ));
        queries.extend(self.rows.iter().zip(bodies).map(|(k, b)| {
            q(
                sql.put,
                vec![SqlParam::Bytes(k), SqlParam::Bytes(b.as_ref())],
            )
        }));
        queries
    }
}

pub(crate) fn snapshot_row(
    rows: Rows,
    prefix: usize,
    columns: &[Option<&[u8]>],
    sink: &mut dyn SnapshotSink,
) -> Result<(), StoreError> {
    let digest = blob(rows, columns, 0)?;
    sink.row(snapshot_suffix(&digest, prefix)?, &blob(rows, columns, 1)?)
}

pub(crate) const fn statements(rows: Rows) -> &'static Statements {
    match rows {
        Rows::Text => &HEX,
        Rows::Binary => &RAW,
    }
}

fn carried(kind: Kind, at: i64, root: u64) -> i64 {
    if kind == Kind::Compaction {
        at
    } else {
        i64::try_from(root).unwrap_or(i64::MAX)
    }
}

const fn digits(value: i64) -> u64 {
    let mut n = value.unsigned_abs();
    let mut count = if value < 0 { 2 } else { 1 };
    while n >= 10 {
        n /= 10;
        count += 1;
    }
    count
}

struct Row {
    root: u64,
    last: u64,
    check: Option<u64>,
    id: String,
    slot: i64,
}

impl Row {
    fn read(rows: Rows, columns: &[Option<&[u8]>]) -> Result<Self, StoreError> {
        let check = match columns.get(2).copied().flatten() {
            Some(_) => check(&blob(rows, columns, 2)?),
            None => None,
        };
        Ok(Self {
            root: unsigned(int(columns, 0)?),
            last: unsigned(int(columns, 1)?),
            check,
            id: std::str::from_utf8(present(columns, 3)?)
                .map_err(|_| invalid("a session id is not UTF-8"))?
                .to_owned(),
            slot: int(columns, 4)?,
        })
    }

    const fn head(&self) -> Head {
        Head {
            epoch: EPOCH,
            last: self.last,
            root: self.root,
            deferred_base: 0,
        }
    }

    const fn tip(&self) -> Tip {
        Tip {
            head: self.head(),
            check: if self.last > 0 { self.check } else { None },
        }
    }
}

impl<H: Sql + ?Sized> SqlGates<H> {
    async fn batch(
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

    async fn row(
        &self,
        access: SqlAccess,
        settle: Settle,
        operation: &'static str,
        statements: &[SqlQuery<'_>],
    ) -> Result<Option<Row>, StoreError> {
        let head = statements.len() - 1;
        let mut read = None;
        let mut sink = |stmt: usize, cols: &[Option<&[u8]>]| {
            if stmt != head {
                return Ok(());
            }
            if read.is_some() {
                return Err(invalid(format!("{operation} answered more than one head")));
            }
            read = Some(Row::read(self.sqlite_rows(), cols)?);
            Ok(())
        };
        self.host
            .stream(access, settle, operation, statements, &mut sink)
            .await?;
        Ok(read)
    }

    fn head_query(&self, session: &Session) -> SqlQuery<'static> {
        q(
            statements(self.sqlite_rows()).head,
            vec![
                SqlParam::Int(signed(session.key())),
                SqlParam::Int(SPAN),
                SqlParam::Int(TAIL),
            ],
        )
    }

    fn owned(session: &Session, row: Row) -> Result<Row, StoreError> {
        if row.id == session.id() {
            return Ok(row);
        }
        Err(StoreError::NotCommitted(format!(
            "session {} shares its key with another session",
            session.id()
        )))
    }

    async fn spill_forget_present(&self) -> Result<bool, StoreError> {
        if self.spill.load(Ordering::Acquire) {
            return Ok(true);
        }
        let mut present = false;
        let mut sink = |_: usize, row: &[Option<&[u8]>]| {
            present = int(row, 0)? != 0;
            Ok(())
        };
        self.batch(
            SqlAccess::Read,
            "mws_spill_present",
            &[q(SPILL_PRESENT, Vec::new())],
            &mut sink,
        )
        .await?;
        if present {
            self.spill.store(true, Ordering::Release);
        }
        Ok(present)
    }

    pub(crate) async fn forget_sqlite(&self, session: &Session) -> Result<bool, StoreError> {
        let key = session.key();
        let owner = || vec![SqlParam::Int(signed(key)), SqlParam::Text(session.id())];
        let range = |sql| {
            let mut p = owner();
            p.push(SqlParam::Int(SPAN));
            q(sql, p)
        };
        let metadata = ForgetMetadata::new(session);
        self.retire_store_rows(
            &metadata.snap,
            &SnapshotRows {
                head: &[],
                rows: &[],
                dropped: &[],
                cleared: true,
            },
        );
        let mut queries = Vec::new();
        if self.spill_forget_present().await? {
            queries.push(range(FORGET_SPILL));
        }
        if !sim::mutated(Mutation::SqliteForgottenGatesKept) {
            queries.push(range(FORGET_GATES));
        }
        queries.extend([
            q(FORGET_ROOT, owner()),
            q(CHANGES, Vec::new()),
            metadata.journals(self.sqlite_rows(), session),
            metadata.delete(self.sqlite_rows()),
            q(CHANGES, Vec::new()),
        ]);
        let mut counts = Vec::new();
        let mut sink = |_: usize, row: &[Option<&[u8]>]| {
            counts.push(int(row, 0)?);
            Ok(())
        };
        self.batch(SqlAccess::Write, "mws_forget", &queries, &mut sink)
            .await?;
        let [roots, meta] = counts.as_slice() else {
            return Err(invalid("mws_forget did not answer with two row counts"));
        };
        if *roots != 0 {
            self.slots.remove_if(&key, |_| true);
            self.last_stored.remove_if(&key, |_| true);
            self.deltas.remove_if(&key, |_| true);
        }
        Ok(*roots != 0 || *meta != 0)
    }

    pub(crate) async fn claim_sqlite(&self, session: &Session) -> Result<Head, StoreError> {
        let stmts = [
            q(
                ENROL,
                vec![
                    SqlParam::Int(signed(session.key())),
                    SqlParam::Text(session.id()),
                ],
            ),
            self.head_query(session),
        ];
        let settle = if self.sole_writer() {
            Settle::Ordered
        } else {
            Settle::Durable
        };
        let row = self
            .row(SqlAccess::Write, settle, "mws_claim", &stmts)
            .await?
            .ok_or_else(|| invalid("mws_claim answered no head"))?;
        let row = Self::owned(session, row)?;
        if self.sole_writer() {
            self.slots.insert(session.key(), row.slot);
        }
        Ok(row.head())
    }

    pub(crate) async fn tip_sqlite(&self, session: &Session) -> Result<Option<Tip>, StoreError> {
        let Some(row) = self
            .row(
                SqlAccess::Read,
                Settle::Durable,
                "mws_tip",
                &[self.head_query(session)],
            )
            .await?
        else {
            return Ok(None);
        };
        Ok(Some(Self::owned(session, row)?.tip()))
    }

    async fn fenced_sqlite(&self, session: &Session) -> GateError {
        match self.tip_sqlite(session).await {
            Ok(Some(tip)) => GateError::Fenced { head: tip.head },
            Ok(None) => GateError::Backend(StoreError::NotCommitted(
                "the session was never claimed".to_owned(),
            )),
            Err(error) => GateError::Backend(error),
        }
    }

    pub(crate) async fn append_sqlite(
        &self,
        session: &Session,
        head: Head,
        gate: &Encoded,
        templates: &[(&Hash, Vec<u8>)],
    ) -> Result<Head, GateError> {
        if gate.header.epoch != head.epoch || gate.header.seq != head.next() {
            return Err(self.fenced_sqlite(session).await);
        }
        self.write_gate_sqlite(session, head, gate, templates, false)
            .await
    }

    pub(crate) async fn claim_and_append_sqlite(
        &self,
        session: &Session,
        expected: Head,
        gate: &Encoded,
        templates: &[(&Hash, Vec<u8>)],
    ) -> Result<Head, GateError> {
        let head = Head {
            epoch: EPOCH,
            ..expected
        };
        if gate.header.epoch != head.epoch || gate.header.seq != head.next() {
            return Err(self.fenced_sqlite(session).await);
        }
        if expected.epoch > 0 {
            if self.slots.get(&session.key()).is_none() {
                let claimed = self
                    .claim_sqlite(session)
                    .await
                    .map_err(GateError::Backend)?;
                if claimed.last != expected.last || claimed.root != expected.root {
                    return Err(GateError::Fenced { head: claimed });
                }
            }
            return self
                .write_gate_sqlite(session, head, gate, templates, false)
                .await;
        }
        self.write_gate_sqlite(session, head, gate, templates, true)
            .await
    }

    async fn write_gate_sqlite(
        &self,
        session: &Session,
        head: Head,
        gate: &Encoded,
        templates: &[(&Hash, Vec<u8>)],
        enrol: bool,
    ) -> Result<Head, GateError> {
        let seq = gate.header.seq;
        let at = i64::try_from(seq)
            .ok()
            .filter(|&a| a < SPAN)
            .ok_or_else(|| {
                GateError::Backend(invalid(format!(
                    "gate {seq} is past the {SEQ_BITS}-bit sequence of the SQLite layout"
                )))
            })?;
        let key = signed(session.key());
        let carried = carried(gate.header.kind, at, head.root);
        let sole = if !enrol && self.sole_writer() {
            let slot = self.slots.get(&session.key()).ok_or_else(|| {
                GateError::Backend(StoreError::NotCommitted(
                    "a sole writer appends only to a session it claimed".to_owned(),
                ))
            })?;
            Some(slot * SPAN + at)
        } else {
            None
        };
        let packed = pack_chunks(&gate.chunks);
        let fixed = digits(key) + digits(SPAN) + digits(at) + digits(carried);
        let limit = self.host.row_bytes_max();
        let sql = statements(self.sqlite_rows());
        let bound = |bytes: usize| fixed + sql.per_byte * bytes as u64;
        let spilled = limit.is_some_and(|lim| bound(gate.bytes.len() + packed.len()) > lim);
        if let Some(lim) = limit
            && bound(gate.bytes.len()) > lim
        {
            return Err(GateError::Backend(invalid(format!(
                "gate {seq} of {} bytes exceeds the host's {lim}-byte row limit",
                gate.bytes.len()
            ))));
        }
        let pieces: Vec<&[u8]> = match limit {
            Some(lim) if spilled => {
                let room = lim
                    .checked_sub(fixed + digits(i64::try_from(packed.len()).unwrap_or(i64::MAX)))
                    .map(|r| r / sql.per_byte)
                    .and_then(|r| usize::try_from(r).ok())
                    .filter(|&r| r > 0)
                    .ok_or_else(|| {
                        GateError::Backend(invalid(format!(
                            "the host's {lim}-byte row limit leaves no room for a chunk piece"
                        )))
                    })?;
                packed.chunks(room).collect()
            }
            _ => Vec::new(),
        };
        let inline: &[u8] = if spilled { &[] } else { &packed };
        let delta = (enrol || sole.is_some())
            .then(|| self.encode_delta(session.key(), seq, gate))
            .flatten();
        let stored: &[u8] = delta
            .as_ref()
            .and_then(|d| d.row.as_deref())
            .unwrap_or(&gate.bytes);
        let stored_len = stored.len() as u64;
        let creates = (!pieces.is_empty() || gate.header.kind == Kind::Compaction)
            && !self.spill.load(Ordering::Acquire)
            && !sim::mutated(Mutation::SpillUnprobed);
        let mut stmts = Vec::with_capacity(templates.len() + pieces.len() + 4);
        if enrol {
            stmts.push(q(
                ENROL_RETURNING,
                vec![SqlParam::Int(key), SqlParam::Text(session.id())],
            ));
        }
        for (digest, body) in templates {
            stmts.push(q(
                sql.put_template,
                vec![SqlParam::Bytes(digest.as_slice()), SqlParam::Bytes(body)],
            ));
        }
        if creates {
            stmts.push(q(CREATE_SPILL, Vec::new()));
        }
        for (idx, piece) in pieces.iter().enumerate() {
            let num = i64::try_from(idx).unwrap_or(i64::MAX);
            stmts.push(match sole {
                Some(id) => q(
                    sql.sole_spill,
                    vec![
                        SqlParam::Int(id),
                        SqlParam::Int(num),
                        SqlParam::Bytes(piece),
                    ],
                ),
                None => q(
                    sql.spill,
                    vec![
                        SqlParam::Int(key),
                        SqlParam::Int(SPAN),
                        SqlParam::Int(at),
                        SqlParam::Int(num),
                        SqlParam::Bytes(piece),
                    ],
                ),
            });
        }
        let gate_idx = stmts.len();
        stmts.push(match sole {
            Some(id) => q(
                sql.sole_gate,
                vec![
                    SqlParam::Int(id),
                    SqlParam::Bytes(stored),
                    SqlParam::Bytes(inline),
                    SqlParam::Int(carried),
                ],
            ),
            None => q(
                sql.gate,
                vec![
                    SqlParam::Int(key),
                    SqlParam::Int(SPAN),
                    SqlParam::Int(at),
                    SqlParam::Bytes(stored),
                    SqlParam::Bytes(inline),
                    SqlParam::Int(carried),
                ],
            ),
        });
        if gate.header.kind == Kind::Compaction {
            stmts.extend(retired(key, head.root, sole));
        }
        let mut landed = 0_u64;
        let mut slot = None;
        let mut sink = |stmt: usize, cols: &[Option<&[u8]>]| {
            if stmt == gate_idx {
                landed += 1;
            } else if enrol && stmt == 0 {
                slot = Some(int(cols, 0)?);
            }
            Ok(())
        };
        let op = if enrol { "mws_claim_gate" } else { "mws_gate" };
        let outcome = self.batch(SqlAccess::Write, op, &stmts, &mut sink).await;
        if outcome.is_ok() && (creates || !pieces.is_empty()) {
            self.spill.store(true, Ordering::Release);
        }
        let ok = outcome.is_ok() && (!enrol || landed == 1);
        self.finish_delta(session.key(), seq, ok, stored_len, delta);
        if let Err(error) = outcome {
            if !enrol && sim::mutated(Mutation::SqliteUncertainRetried) {
                return Err(GateError::Backend(StoreError::NotCommitted(
                    "the gate failed".to_owned(),
                )));
            }
            if sole.is_some() && sim::mutated(Mutation::SqliteDuplicateCommitted) {
                return Ok(head.after(gate.header.kind, seq));
            }
            return Err(map_gate_write_err(error));
        }
        if let Some(slot) = slot {
            self.slots.insert(session.key(), slot);
        }
        match (sole, landed) {
            (Some(_), _) | (None, 1) => Ok(head.after(gate.header.kind, seq)),
            (None, 0) => {
                let tip = self
                    .tip_sqlite(session)
                    .await
                    .map_err(|_| GateError::Uncertain)?
                    .ok_or_else(|| {
                        GateError::Backend(StoreError::NotCommitted(
                            "the session was never claimed".to_owned(),
                        ))
                    })?;
                match resolve(gate, head, tip) {
                    Resolution::Committed(h) => Ok(h),
                    Resolution::Retry | Resolution::Fenced(_) => {
                        Err(GateError::Fenced { head: tip.head })
                    }
                }
            }
            (None, n) => Err(GateError::Backend(invalid(format!(
                "gate {seq} landed {n} gate rows"
            )))),
        }
    }

    async fn fetch_spilled_chunks(
        &self,
        query: &SqlQuery<'_>,
        op: &'static str,
        packed: &mut BTreeMap<u64, Vec<u8>>,
    ) -> Result<(), StoreError> {
        self.spill.store(true, Ordering::Release);
        let rows = self.sqlite_rows();
        let mut sink = |_: usize, cols: &[Option<&[u8]>]| {
            let seq = unsigned(int(cols, 0)?);
            packed
                .entry(seq)
                .or_default()
                .extend_from_slice(&blob(rows, cols, 1)?);
            Ok(())
        };
        self.batch(SqlAccess::Read, op, std::slice::from_ref(query), &mut sink)
            .await
    }

    async fn fetch_snapshot_tail(
        &self,
        start: &[u8],
        end: &[u8],
        page_rows: i64,
        source: Option<&std::sync::Arc<nanocode_sync::Rows>>,
        sink: &mut dyn SnapshotSink,
    ) -> Result<(), StoreError> {
        let rows = self.sqlite_rows();
        let sql = statements(rows);
        let prefix = start.len();
        if let Some(source) = source
            && let Some(missing) = sink.lazy_rows(source, start)
        {
            if !missing.is_empty() {
                let stmts: Vec<_> = missing
                    .iter()
                    .map(|k| q(sql.template, vec![SqlParam::Bytes(k)]))
                    .collect();
                let mut each = |stmt: usize, cols: &[Option<&[u8]>]| {
                    sink.row(
                        snapshot_suffix(&missing[stmt], prefix)?,
                        &blob(rows, cols, 0)?,
                    )
                };
                self.batch(SqlAccess::Read, "mws_snapshot_missing", &stmts, &mut each)
                    .await?;
            }
            return Ok(());
        }
        let mut from = start.to_vec();
        from.push(0);
        loop {
            let mut seen = 0_i64;
            let mut last: Option<Vec<u8>> = None;
            let stmts = [q(
                sql.records_page,
                vec![
                    SqlParam::Bytes(&from),
                    SqlParam::Bytes(end),
                    SqlParam::Int(page_rows),
                ],
            )];
            let mut each = |_: usize, cols: &[Option<&[u8]>]| {
                seen += 1;
                last = Some(blob(rows, cols, 0)?.into_owned());
                snapshot_row(rows, prefix, cols, sink)
            };
            self.batch(SqlAccess::Read, "mws_snapshot_page", &stmts, &mut each)
                .await?;
            match last {
                Some(mut k) if seen == page_rows => {
                    k.push(0);
                    from = k;
                }
                _ => return Ok(()),
            }
        }
    }

    pub(crate) async fn open_live_sqlite(
        &self,
        session: &Session,
        snapshot: &mut dyn SnapshotSink,
        live_sink: &mut dyn LiveSink,
    ) -> Result<OpenedLive, StoreError> {
        let rows = self.sqlite_rows();
        let sql = statements(rows);
        let (start, end) = snapshot_rows_range(session);
        let key = signed(session.key());
        let source = self.row_source();
        if let Some(ref src) = source {
            snapshot.rows(src, &start);
        }
        let wants_chunks = live_sink.wants_chunks();
        let known_spill = wants_chunks
            && (self.spill.load(Ordering::Acquire) || sim::mutated(Mutation::SpillUnprobed));
        let mut spill_present = known_spill;
        let mut packed: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        let mut found_snap = false;
        let mut head_row: Option<Row> = None;
        let mut expected_seq = 0_u64;
        let mut saw_gates = false;
        let mut undelta = Undelta::new(session.key());
        let mut gate_error: Option<StoreError> = None;
        let mut orphaned = false;
        let live_params = || {
            vec![
                SqlParam::Int(key),
                SqlParam::Int(SPAN),
                SqlParam::Bytes(&start),
            ]
        };
        {
            let mut queries = vec![
                q(sql.template, vec![SqlParam::Bytes(&start)]),
                self.head_query(session),
                q(
                    if wants_chunks {
                        sql.live_if_no_snap_chunks
                    } else {
                        sql.live_if_no_snap
                    },
                    live_params(),
                ),
            ];
            if wants_chunks {
                queries.push(if known_spill {
                    q(sql.spilled_live, live_params())
                } else {
                    q(SPILL_PRESENT, Vec::new())
                });
            }
            let mut each = |stmt: usize, cols: &[Option<&[u8]>]| match stmt {
                0 => {
                    found_snap = true;
                    snapshot.row(&[], &blob(rows, cols, 0)?)
                }
                1 => {
                    if head_row.is_some() {
                        return Err(invalid("mws_tip answered more than one row"));
                    }
                    let row = Self::owned(session, Row::read(rows, cols)?)?;
                    if self.sole_writer() {
                        self.slots.insert(session.key(), row.slot);
                    }
                    let head = row.head();
                    expected_seq = head.root.max(1);
                    if !found_snap && head.last > 0 {
                        live_sink.head(head)?;
                    }
                    head_row = Some(row);
                    Ok(())
                }
                2 => {
                    if found_snap || gate_error.is_some() || orphaned {
                        return Ok(());
                    }
                    let Some(ref row) = head_row else {
                        gate_error = Some(invalid("the live gates arrived before the head"));
                        return Ok(());
                    };
                    let seq = unsigned(int(cols, 0)?);
                    if seq != expected_seq {
                        return Err(invalid(format!(
                            "the live gates skip from {expected_seq} to {seq}"
                        )));
                    }
                    let raw = blob(rows, cols, 1)?;
                    match undelta.gate(seq, raw.as_ref()) {
                        Ok(undone) => {
                            let checked_bytes = match &undone {
                                crate::delta::Undone::Record(r) => *r,
                                crate::delta::Undone::Plain(_) => raw.as_ref(),
                            };
                            if seq == row.last && check(checked_bytes) != row.check {
                                return Err(invalid(
                                    "the last gate's check disagrees with the head",
                                ));
                            }
                            deliver_undone(seq, undone, live_sink)?;
                        }
                        Err(error) => {
                            if undelta.orphaned() {
                                orphaned = true;
                                return Ok(());
                            }
                            return Err(error);
                        }
                    }
                    if wants_chunks && cols.get(2).and_then(|c| *c).is_some() {
                        let chunk_raw = blob(rows, cols, 2)?;
                        if !chunk_raw.is_empty() {
                            packed.entry(seq).or_default().extend_from_slice(&chunk_raw);
                        }
                    }
                    expected_seq = seq.saturating_add(1);
                    saw_gates = true;
                    Ok(())
                }
                3 if wants_chunks => {
                    if !known_spill {
                        spill_present = int(cols, 0)? > 0;
                        return Ok(());
                    }
                    if found_snap || gate_error.is_some() || orphaned {
                        return Ok(());
                    }
                    packed
                        .entry(unsigned(int(cols, 0)?))
                        .or_default()
                        .extend_from_slice(&blob(rows, cols, 1)?);
                    Ok(())
                }
                _ => Ok(()),
            };
            self.batch(SqlAccess::Read, "mws_open_live", &queries, &mut each)
                .await?;
        }
        if let Some(error) = gate_error {
            return Err(error);
        }
        let Some(row) = head_row else {
            return Ok(OpenedLive::Absent);
        };
        let (head, tip) = (row.head(), row.tip());
        if found_snap {
            self.fetch_snapshot_tail(&start, &end, SNAPSHOT_PAGE_ROWS, source.as_ref(), snapshot)
                .await?;
            return Ok(OpenedLive::Snapshot(tip));
        }
        if head.last == 0 {
            return Ok(OpenedLive::Live(head, None));
        }
        if orphaned {
            return Ok(OpenedLive::Live(
                self.live_sqlite(session, live_sink).await?,
                tip.check,
            ));
        }
        if !saw_gates || expected_seq != head.last.saturating_add(1) {
            return Err(invalid(format!(
                "the live gates ended at {} before head {}",
                expected_seq.saturating_sub(1),
                head.last
            )));
        }
        if wants_chunks {
            if spill_present && !known_spill {
                let spilled = q(sql.spilled_live, live_params());
                self.fetch_spilled_chunks(&spilled, "mws_open_live_spill", &mut packed)
                    .await?;
            }
            for (seq, chunks) in decode_packed_chunks(packed, true)? {
                for (ord, (hash, body)) in chunks.into_iter().enumerate() {
                    let Ok(ord) = u32::try_from(ord) else {
                        break;
                    };
                    live_sink.chunk_owned(ChunkKey { seq, ord, hash }, body)?;
                }
            }
        }
        Ok(OpenedLive::Live(head, tip.check))
    }

    pub(crate) async fn live_sqlite(
        &self,
        session: &Session,
        sink: &mut dyn LiveSink,
    ) -> Result<Head, StoreError> {
        self.live_range_sqlite(session, 0, None, sink).await
    }

    pub(crate) async fn live_after_sqlite(
        &self,
        session: &Session,
        after: u64,
        sink: &mut dyn LiveSink,
    ) -> Result<Head, StoreError> {
        self.live_range_sqlite(session, after, None, sink).await
    }

    pub(crate) async fn gates_after_sqlite(
        &self,
        session: &Session,
        after: u64,
        limit: u64,
        sink: &mut dyn LiveSink,
    ) -> Result<Head, StoreError> {
        let until = Some(after.saturating_add(limit).min(SEQ_MAX));
        let read = match self
            .stream_range_sqlite(session, after, until, after, true, sink)
            .await
        {
            (_, Again::Chain) => {
                let from = keyframe_floor(after.saturating_add(1)).saturating_sub(1);
                self.stream_range_sqlite(session, after, until, from, true, sink)
                    .await
            }
            read => read,
        };
        match read {
            (_, Again::Root(root)) => {
                let next_after = root.saturating_sub(1);
                let next_until = Some(next_after.saturating_add(limit).min(SEQ_MAX));
                self.stream_range_sqlite(session, next_after, next_until, next_after, true, sink)
                    .await
                    .0
            }
            (read, _) => read,
        }
    }

    pub(crate) async fn live_range_sqlite(
        &self,
        session: &Session,
        after: u64,
        until: Option<u64>,
        sink: &mut dyn LiveSink,
    ) -> Result<Head, StoreError> {
        match self
            .stream_range_sqlite(session, after, until, after, false, sink)
            .await
        {
            (_, Again::Chain) => {
                let from = keyframe_floor(after.saturating_add(1)).saturating_sub(1);
                self.stream_range_sqlite(session, after, until, from, false, sink)
                    .await
                    .0
            }
            (read, _) => read,
        }
    }

    async fn stream_range_sqlite(
        &self,
        session: &Session,
        after: u64,
        until: Option<u64>,
        from: u64,
        history: bool,
        sink: &mut dyn LiveSink,
    ) -> (Result<Head, StoreError>, Again) {
        let key = signed(session.key());
        let rows = self.sqlite_rows();
        let sql = statements(rows);
        let query = match until {
            Some(u) => q(
                sql.live_range,
                vec![
                    SqlParam::Int(key),
                    SqlParam::Int(SPAN),
                    SqlParam::Int(signed(from)),
                    SqlParam::Int(signed(u.min(SEQ_MAX))),
                ],
            ),
            None if after == 0 => q(sql.live, vec![SqlParam::Int(key), SqlParam::Int(SPAN)]),
            None => q(
                sql.live_after,
                vec![
                    SqlParam::Int(key),
                    SqlParam::Int(SPAN),
                    SqlParam::Int(signed(from)),
                ],
            ),
        };
        let label = if history { "history" } else { "live" };
        let op = if history {
            "mws_gates_after"
        } else {
            "mws_live"
        };
        let stmts = [self.head_query(session), query];
        let mut read: Option<(Head, u64)> = None;
        let mut failed = None;
        let mut undelta = Undelta::new(session.key());
        let mut on_row = |stmt: usize, cols: &[Option<&[u8]>]| {
            if stmt == 0 {
                let head = Self::owned(session, Row::read(rows, cols)?)?.head();
                if from == after {
                    sink.head(head)?;
                }
                let start = if history {
                    from.saturating_add(1)
                } else {
                    head.first().max(from.saturating_add(1))
                };
                read = Some((head, start));
                return Ok(());
            }
            let Some((head, expected)) = read.as_mut() else {
                failed = Some(invalid(format!(
                    "the {label} gates arrived before the head"
                )));
                return Ok(());
            };
            let seq = unsigned(int(cols, 0)?);
            if history && seq != *expected && *expected < head.root && seq == head.root {
                *expected = seq;
            }
            if seq != *expected {
                return Err(invalid(format!(
                    "the {label} gates skip from {expected} to {seq}"
                )));
            }
            let body = blob(rows, cols, 1)?;
            let undone = undelta.gate(seq, &body)?;
            if seq > after {
                deliver_undone(seq, undone, sink)?;
            }
            *expected += 1;
            Ok(())
        };
        if let Err(error) = self.batch(SqlAccess::Read, op, &stmts, &mut on_row).await {
            let again = if undelta.orphaned() && from == after {
                Again::Chain
            } else {
                Again::No
            };
            return (Err(error), again);
        }
        if let Some(error) = failed {
            return (Err(error), Again::No);
        }
        let Some((head, expected)) = read else {
            return (
                Err(StoreError::NotCommitted(
                    "the session was never claimed".to_owned(),
                )),
                Again::No,
            );
        };
        let end = until.map_or(head.last, |u| u.min(head.last));
        if head.last > 0 && expected <= end {
            let again = if history && end < head.root && after < head.root {
                Again::Root(head.root)
            } else {
                Again::No
            };
            return (
                Err(invalid(format!(
                    "the {label} gates end at {} below {end}",
                    expected - 1
                ))),
                again,
            );
        }
        (Ok(head), Again::No)
    }

    pub(crate) async fn session_tips_sqlite(&self) -> Result<Vec<(String, u64)>, StoreError> {
        let mut tips = Vec::new();
        let mut on_row = |_: usize, cols: &[Option<&[u8]>]| {
            let bytes = cols
                .first()
                .copied()
                .flatten()
                .ok_or_else(|| invalid("mws_root session id is null"))?;
            let id = String::from_utf8(bytes.to_vec())
                .map_err(|_| invalid("mws_root session id is not utf-8"))?;
            tips.push((id, unsigned(int(cols, 1)?)));
            Ok(())
        };
        self.batch(
            SqlAccess::Read,
            "mws_session_tips",
            &[q(SESSION_TIPS_SQLITE, vec![SqlParam::Int(SPAN)])],
            &mut on_row,
        )
        .await?;
        Ok(tips)
    }

    pub(crate) async fn live_tip_sqlite(
        &self,
        session: &Session,
        sink: &mut dyn LiveSink,
    ) -> Result<Head, StoreError> {
        let rows = self.sqlite_rows();
        let stmts = [
            self.head_query(session),
            q(
                statements(rows).live_tip,
                vec![SqlParam::Int(signed(session.key())), SqlParam::Int(SPAN)],
            ),
        ];
        let mut read: Option<Head> = None;
        let mut chained = None;
        let mut on_row = |stmt: usize, cols: &[Option<&[u8]>]| {
            if stmt == 0 {
                let head = Self::owned(session, Row::read(rows, cols)?)?.head();
                sink.head(Head {
                    root: if head.last > 0 { head.last } else { head.root },
                    ..head
                })?;
                read = Some(head);
                return Ok(());
            }
            if read.is_none() {
                return Err(invalid("the tip gate arrived before the head"));
            }
            let (seq, body) = (unsigned(int(cols, 0)?), blob(rows, cols, 1)?);
            if is_delta(&body) {
                chained = Some(seq);
                return Ok(());
            }
            sink.gate(seq, &body)
        };
        self.batch(SqlAccess::Read, "mws_live_tip", &stmts, &mut on_row)
            .await?;
        let head = read
            .ok_or_else(|| StoreError::NotCommitted("the session was never claimed".to_owned()))?;
        if let Some(seq) = chained {
            self.chained_sqlite(session, seq, sink).await?;
        }
        Ok(head)
    }

    async fn chained_sqlite(
        &self,
        session: &Session,
        seq: u64,
        sink: &mut dyn LiveSink,
    ) -> Result<(), StoreError> {
        let rows = self.sqlite_rows();
        let from = keyframe_floor(seq).saturating_sub(1);
        let stmts = [q(
            statements(rows).live_range,
            vec![
                SqlParam::Int(signed(session.key())),
                SqlParam::Int(SPAN),
                SqlParam::Int(signed(from)),
                SqlParam::Int(signed(seq)),
            ],
        )];
        let mut undelta = Undelta::new(session.key());
        let mut delivered = false;
        let mut on_row = |_: usize, cols: &[Option<&[u8]>]| {
            let at = unsigned(int(cols, 0)?);
            let body = blob(rows, cols, 1)?;
            let undone = undelta.gate(at, &body)?;
            if at == seq {
                delivered = true;
                deliver_undone(seq, undone, sink)?;
            }
            Ok(())
        };
        self.batch(SqlAccess::Read, "mws_gate_chain", &stmts, &mut on_row)
            .await?;
        if delivered {
            Ok(())
        } else {
            Err(invalid(format!(
                "delta gate {seq} has no chain to its keyframe"
            )))
        }
    }

    pub(crate) async fn chunks_sqlite(
        &self,
        session: &Session,
        keys: &[ChunkKey],
        sink: &mut dyn ChunkSink,
    ) -> Result<(), StoreError> {
        if keys.is_empty() {
            return Ok(());
        }
        let (_, list) = seq_json_list(keys);
        let (key, rows) = (signed(session.key()), self.sqlite_rows());
        let sql = statements(rows);
        let params = || {
            vec![
                SqlParam::Int(key),
                SqlParam::Int(SPAN),
                SqlParam::Text(&list),
            ]
        };
        let spilled = q(sql.spilled, params());
        let known = self.spill.load(Ordering::Acquire) || sim::mutated(Mutation::SpillUnprobed);
        let stmts = [
            q(sql.chunked, params()),
            if known {
                spilled.clone()
            } else {
                q(SPILL_PRESENT, Vec::new())
            },
        ];
        let mut present = known;
        let mut packed: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        let mut on_row = |stmt: usize, cols: &[Option<&[u8]>]| {
            if stmt == 1 && !known {
                present = int(cols, 0)? > 0;
                return Ok(());
            }
            packed
                .entry(unsigned(int(cols, 0)?))
                .or_default()
                .extend_from_slice(&blob(rows, cols, 1)?);
            Ok(())
        };
        self.batch(SqlAccess::Read, "mws_chunks", &stmts, &mut on_row)
            .await?;
        if present && !known {
            self.fetch_spilled_chunks(&spilled, "mws_chunks", &mut packed)
                .await?;
        }
        let mut gates = decode_packed_chunks(packed, false)?;
        let mut counts: HashMap<(u64, u32), usize> = HashMap::with_capacity(keys.len());
        for c in keys {
            *counts.entry((c.seq, c.ord)).or_default() += 1;
        }
        for c in keys {
            let (hash, body) = gates
                .get_mut(&c.seq)
                .and_then(|g| g.get_mut(usize::try_from(c.ord).ok()?))
                .ok_or_else(|| StoreError::NotCommitted("a chunk row is missing".to_owned()))?;
            if *hash != c.hash {
                return Err(invalid("a chunk row holds another hash"));
            }
            let rem = counts.get_mut(&(c.seq, c.ord)).expect("chunk key counted");
            if *rem == 1 {
                *rem = 0;
                sink.chunk_owned(*c, std::mem::take(body))?;
            } else {
                *rem -= 1;
                sink.chunk(*c, body)?;
            }
        }
        Ok(())
    }

    pub(crate) async fn template_sqlite(
        &self,
        digest: &Hash,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let rows = self.sqlite_rows();
        let mut body = None;
        let mut sink = |_: usize, cols: &[Option<&[u8]>]| {
            if body.is_some() {
                return Err(invalid("mws_template answered more than one row"));
            }
            body = Some(blob(rows, cols, 0)?.into_owned());
            Ok(())
        };
        self.batch(
            SqlAccess::Read,
            "mws_template",
            &[q(statements(rows).template, vec![SqlParam::Bytes(digest)])],
            &mut sink,
        )
        .await?;
        body.map(|s| open_template(digest, s).map_err(|e| invalid(e.to_string())))
            .transpose()
    }

    pub(crate) fn sealed_template(body: &[u8]) -> Result<Vec<u8>, StoreError> {
        let sealed = seal_template(body, Level::MIN).map_err(|e| invalid(e.to_string()))?;
        Ok(sealed.unwrap_or_else(|| body.to_vec()))
    }

    pub(crate) async fn put_template_sqlite(
        &self,
        digest: &Hash,
        body: &[u8],
    ) -> Result<(), StoreError> {
        let stored = Self::sealed_template(body)?;
        let settle = if self.sole_writer() {
            Settle::Ordered
        } else {
            Settle::Durable
        };
        self.stream_noop(
            SqlAccess::Write,
            settle,
            "mws_put_template",
            &[q(
                statements(self.sqlite_rows()).put_template,
                vec![SqlParam::Bytes(digest), SqlParam::Bytes(&stored)],
            )],
        )
        .await
    }

    pub(crate) async fn put_record_sqlite(
        &self,
        session: &Session,
        body: &[u8],
    ) -> Result<(), StoreError> {
        self.put_keyed_sqlite(&record_key(session), body, "mws_put_record")
            .await
    }

    pub(crate) async fn put_snapshot_sqlite(
        &self,
        session: &Session,
        body: &[u8],
    ) -> Result<(), StoreError> {
        let key = snapshot_key(session);
        let sql = statements(self.sqlite_rows());
        if let Some(lim) = self.host.row_bytes_max()
            && sql.per_byte * (key.len() + body.len()) as u64 + 64 >= lim
        {
            return Ok(());
        }
        self.stream_noop(
            SqlAccess::Write,
            Settle::Ordered,
            "mws_put_snapshot",
            &[q(
                sql.put_snapshot,
                vec![SqlParam::Bytes(&key), SqlParam::Bytes(body)],
            )],
        )
        .await
    }

    pub(crate) async fn put_keyed_sqlite(
        &self,
        key: &[u8],
        body: &[u8],
        name: &'static str,
    ) -> Result<(), StoreError> {
        self.stream_noop(
            SqlAccess::Write,
            Settle::Durable,
            name,
            &[q(
                statements(self.sqlite_rows()).put_record,
                vec![SqlParam::Bytes(key), SqlParam::Bytes(body)],
            )],
        )
        .await
    }

    pub(crate) async fn put_keyed_many_sqlite(
        &self,
        entries: &[(Vec<u8>, &[u8])],
        name: &'static str,
    ) -> Result<(), StoreError> {
        if entries.is_empty() {
            return Ok(());
        }
        let sql = statements(self.sqlite_rows()).put_record;
        let stmts: Vec<_> = entries
            .iter()
            .map(|(k, b)| q(sql, vec![SqlParam::Bytes(k), SqlParam::Bytes(b)]))
            .collect();
        self.stream_noop(SqlAccess::Write, Settle::Durable, name, &stmts)
            .await
    }

    pub(crate) async fn keyed_sqlite(
        &self,
        key: &[u8],
        name: &'static str,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let rows = self.sqlite_rows();
        let mut body = None;
        let mut sink = |_: usize, cols: &[Option<&[u8]>]| {
            body = Some(blob(rows, cols, 0)?.into_owned());
            Ok(())
        };
        self.batch(
            SqlAccess::Read,
            name,
            &[q(statements(rows).template, vec![SqlParam::Bytes(key)])],
            &mut sink,
        )
        .await?;
        Ok(body)
    }

    pub(crate) async fn keyed_many_sqlite(
        &self,
        keys: &[Vec<u8>],
        name: &'static str,
    ) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        let rows = self.sqlite_rows();
        let mut bodies = vec![None; keys.len()];
        if keys.is_empty() {
            return Ok(bodies);
        }
        let sql = statements(rows).template;
        let stmts: Vec<_> = keys
            .iter()
            .map(|k| q(sql, vec![SqlParam::Bytes(k)]))
            .collect();
        let total = bodies.len();
        let mut sink = |stmt: usize, cols: &[Option<&[u8]>]| {
            let slot = bodies
                .get_mut(stmt)
                .ok_or_else(|| invalid(format!("{name} answered statement {stmt} of {total}")))?;
            *slot = Some(blob(rows, cols, 0)?.into_owned());
            Ok(())
        };
        self.batch(SqlAccess::Read, name, &stmts, &mut sink).await?;
        Ok(bodies)
    }

    pub(crate) async fn snapshot_sqlite(
        &self,
        session: &Session,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        self.keyed_sqlite(&snapshot_key(session), "mws_snapshot")
            .await
    }

    pub(crate) async fn put_snapshot_rows_sqlite(
        &self,
        session: &Session,
        write: SnapshotRows<'_>,
    ) -> Result<bool, StoreError> {
        let key = snapshot_key(session);
        if !write.fits(&key, 1, self.host.row_bytes_max()) {
            return Ok(false);
        }
        self.retire_store_rows(&key, &write);
        let s = statements(self.sqlite_rows());
        let sql = SnapshotSql {
            put: s.put_snapshot,
            drop_one: s.drop_record,
            drop_range: s.drop_records,
        };
        let total: usize = write.rows.iter().map(|(_, b)| b.len()).sum();
        if total <= SNAPSHOT_WRITE_BATCH_BYTES || write.rows.len() <= 1 {
            let keys = SnapshotKeys::new(session, &write);
            let bodies: Vec<_> = write.rows.iter().map(|(_, b)| b.read()).collect();
            let queries = keys.queries(write, &bodies, &sql);
            self.stream_noop(
                SqlAccess::Write,
                Settle::Ordered,
                "mws_put_snapshot",
                &queries,
            )
            .await?;
            return Ok(true);
        }
        let mut start = 0;
        let mut generation: Option<[u8; 4]> = None;
        while start < write.rows.len() {
            let (mut bytes, mut end) = (0usize, start);
            while end < write.rows.len()
                && (end == start || bytes + write.rows[end].1.len() <= SNAPSHOT_WRITE_BATCH_BYTES)
            {
                if generation.is_none() && write.rows[end].0.len() >= 6 && write.rows[end].0[0] == 0
                {
                    generation = write.rows[end].0[2..6].try_into().ok();
                }
                bytes += write.rows[end].1.len();
                end += 1;
            }
            let batch_keys: Vec<_> = write.rows[start..end]
                .iter()
                .map(|(sfx, _)| [key.as_slice(), sfx].concat())
                .collect();
            let batch_bodies: Vec<_> = write.rows[start..end]
                .iter()
                .map(|(_, b)| b.read())
                .collect();
            let queries: Vec<_> = batch_keys
                .iter()
                .zip(&batch_bodies)
                .map(|(k, b)| {
                    q(
                        sql.put,
                        vec![SqlParam::Bytes(k), SqlParam::Bytes(b.as_ref())],
                    )
                })
                .collect();
            self.stream_noop(
                SqlAccess::Write,
                Settle::Ordered,
                "mws_put_snapshot",
                &queries,
            )
            .await?;
            start = end;
        }
        let (range_start, range_end) = snapshot_chunks_range(session);
        let dropped: Vec<_> = write
            .dropped
            .iter()
            .map(|sfx| [key.as_slice(), sfx].concat())
            .collect();
        let mut final_q = Vec::with_capacity(dropped.len() + 2);
        if write.cleared {
            if let Some(gen_bytes) = generation.as_ref() {
                final_q.push(q(
                    "DELETE FROM mws_template WHERE digest >= ?1 AND digest < ?2 AND substr(digest, ?3, 4) != ?4",
                    vec![
                        SqlParam::Bytes(&range_start),
                        SqlParam::Bytes(&range_end),
                        SqlParam::Int((key.len() + 3) as i64),
                        SqlParam::Bytes(gen_bytes),
                    ],
                ));
            } else {
                final_q.push(q(
                    sql.drop_range,
                    vec![SqlParam::Bytes(&range_start), SqlParam::Bytes(&range_end)],
                ));
            }
        } else {
            final_q.extend(
                dropped
                    .iter()
                    .map(|k| q(sql.drop_one, vec![SqlParam::Bytes(k)])),
            );
        }
        final_q.push(q(
            sql.put,
            vec![SqlParam::Bytes(&key), SqlParam::Bytes(write.head)],
        ));
        self.stream_noop(
            SqlAccess::Write,
            Settle::Ordered,
            "mws_put_snapshot",
            &final_q,
        )
        .await?;
        Ok(true)
    }

    async fn snapshot_pages(
        &self,
        session: &Session,
        sink: &mut dyn SnapshotSink,
        tip: bool,
    ) -> Result<Option<Row>, StoreError> {
        let rows = self.sqlite_rows();
        let sql = statements(rows);
        let (start, end) = snapshot_rows_range(session);
        let prefix = start.len();
        let mut head_row: Option<Row> = None;
        if let Some(source) = self.row_source() {
            sink.rows(&source, &start);
            let mut found_head = false;
            {
                let mut stmts = vec![q(sql.template, vec![SqlParam::Bytes(&start)])];
                if tip {
                    stmts.push(self.head_query(session));
                }
                let mut each = |stmt: usize, cols: &[Option<&[u8]>]| match stmt {
                    0 => {
                        found_head = true;
                        sink.row(&[], &blob(rows, cols, 0)?)
                    }
                    1 => {
                        if head_row.is_some() {
                            return Err(invalid("mws_tip answered more than one row"));
                        }
                        head_row = Some(Row::read(rows, cols)?);
                        Ok(())
                    }
                    _ => Ok(()),
                };
                self.batch(SqlAccess::Read, "mws_snapshot_head", &stmts, &mut each)
                    .await?;
            }
            if found_head {
                self.fetch_snapshot_tail(&start, &end, SNAPSHOT_ROW_PAGE_ROWS, Some(&source), sink)
                    .await?;
            }
            return Ok(head_row);
        }
        let mut from = start;
        let mut first = true;
        loop {
            let mut seen = 0_i64;
            let mut last: Option<Vec<u8>> = None;
            {
                let mut stmts = vec![q(
                    sql.records_page,
                    vec![
                        SqlParam::Bytes(&from),
                        SqlParam::Bytes(&end),
                        SqlParam::Int(SNAPSHOT_PAGE_ROWS),
                    ],
                )];
                if first && tip {
                    stmts.push(self.head_query(session));
                }
                let mut each = |stmt: usize, cols: &[Option<&[u8]>]| match stmt {
                    0 => {
                        seen += 1;
                        last = Some(blob(rows, cols, 0)?.into_owned());
                        snapshot_row(rows, prefix, cols, sink)
                    }
                    1 => {
                        if head_row.is_some() {
                            return Err(invalid("mws_tip answered more than one row"));
                        }
                        head_row = Some(Row::read(rows, cols)?);
                        Ok(())
                    }
                    _ => Ok(()),
                };
                self.batch(SqlAccess::Read, "mws_snapshot_page", &stmts, &mut each)
                    .await?;
            }
            first = false;
            match last {
                Some(mut k) if seen == SNAPSHOT_PAGE_ROWS => {
                    k.push(0);
                    from = k;
                }
                _ => return Ok(head_row),
            }
        }
    }

    pub(crate) async fn snapshot_rows_sqlite(
        &self,
        session: &Session,
        sink: &mut dyn SnapshotSink,
    ) -> Result<(), StoreError> {
        if crate::sections::pages_sections() {
            self.snapshot_pages(session, sink, false).await?;
            return Ok(());
        }
        let rows = self.sqlite_rows();
        let (start, end) = snapshot_rows_range(session);
        let prefix = start.len();
        let mut each = |_: usize, cols: &[Option<&[u8]>]| snapshot_row(rows, prefix, cols, sink);
        self.batch(
            SqlAccess::Read,
            "mws_snapshot",
            &[q(
                statements(rows).records,
                vec![SqlParam::Bytes(&start), SqlParam::Bytes(&end)],
            )],
            &mut each,
        )
        .await
    }

    pub(crate) async fn snapshot_rows_and_tip_sqlite(
        &self,
        session: &Session,
        sink: &mut dyn SnapshotSink,
    ) -> Result<Option<Tip>, StoreError> {
        let head_row = if crate::sections::pages_sections() {
            self.snapshot_pages(session, sink, true).await?
        } else {
            let rows = self.sqlite_rows();
            let (start, end) = snapshot_rows_range(session);
            let prefix = start.len();
            let stmts = [
                q(
                    statements(rows).records,
                    vec![SqlParam::Bytes(&start), SqlParam::Bytes(&end)],
                ),
                self.head_query(session),
            ];
            let mut head_row = None;
            let mut each = |stmt: usize, cols: &[Option<&[u8]>]| match stmt {
                0 => snapshot_row(rows, prefix, cols, sink),
                1 => {
                    if head_row.is_some() {
                        return Err(invalid("mws_tip answered more than one row"));
                    }
                    head_row = Some(Row::read(rows, cols)?);
                    Ok(())
                }
                _ => Ok(()),
            };
            self.batch(SqlAccess::Read, "mws_snapshot_tip", &stmts, &mut each)
                .await?;
            head_row
        };
        let Some(row) = head_row else {
            return Ok(None);
        };
        Ok(Some(Self::owned(session, row)?.tip()))
    }

    pub(crate) async fn records_sqlite(&self) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
        let rows = self.sqlite_rows();
        let mut records = Vec::new();
        let mut sink = |_: usize, cols: &[Option<&[u8]>]| {
            records.push((
                record_id(&blob(rows, cols, 0)?)?,
                blob(rows, cols, 1)?.into_owned(),
            ));
            Ok(())
        };
        self.batch(
            SqlAccess::Read,
            "mws_records",
            &[q(
                statements(rows).records,
                vec![SqlParam::Bytes(RECORD_PREFIX), SqlParam::Bytes(RECORD_END)],
            )],
            &mut sink,
        )
        .await?;
        Ok(records)
    }
}
