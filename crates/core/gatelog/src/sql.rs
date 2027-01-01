use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
#[cfg(not(nanocode_gates_only))]
use std::sync::atomic::AtomicU8;

use nanocode_durability_core::{
    Migration, Schema, Settle, Sql, SqlAccess, SqlDialect, SqlParam, SqlQuery, StoreError,
    StoreFuture, migrate_format,
};
use nanocode_sync::{Atom, AtomMap};

use crate::delta::{Undone, keyframed};
use crate::formats::FAMILY;
#[cfg(not(nanocode_gates_only))]
use crate::formats::LOG_FAMILY;
use crate::store::{
    ChunkKey, ChunkSink, GateError, GateStore, Head, LiveSink, Opened, OpenedLive, Session,
    SnapshotRows, SnapshotSink, Tip, cells_key,
};
use crate::wire::{Encoded, Hash, Kind};

#[cfg(nanocode_gates_only)]
const SCHEMA_PG: &[&str] = &[];

#[cfg(not(nanocode_gates_only))]
const SCHEMA_PG: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS mws_head (session BIGINT PRIMARY KEY, epoch BIGINT NOT NULL, last BIGINT NOT NULL, root BIGINT NOT NULL, root_day INTEGER NOT NULL, checksum BIGINT NOT NULL, id TEXT NOT NULL) WITH (fillfactor = 60)",
    "CREATE TABLE IF NOT EXISTS mws_gate (session BIGINT NOT NULL, seq BIGINT NOT NULL, day INTEGER NOT NULL, body BYTEA NOT NULL, PRIMARY KEY (session, seq, day)) PARTITION BY RANGE (day)",
    "ALTER TABLE mws_gate ALTER COLUMN body SET STORAGE EXTERNAL",
    "CREATE TABLE IF NOT EXISTS mws_chunk (session BIGINT NOT NULL, seq BIGINT NOT NULL, ord INTEGER NOT NULL, day INTEGER NOT NULL, hash BYTEA NOT NULL, body BYTEA NOT NULL, PRIMARY KEY (session, seq, ord, day)) PARTITION BY RANGE (day)",
    "ALTER TABLE mws_chunk ALTER COLUMN body SET STORAGE EXTERNAL",
    "CREATE TABLE IF NOT EXISTS mws_template (digest BYTEA PRIMARY KEY, body BYTEA NOT NULL)",
    "ALTER TABLE mws_template ALTER COLUMN body SET STORAGE EXTERNAL",
    "CREATE OR REPLACE FUNCTION mws_days(first integer, count integer) RETURNS integer LANGUAGE plpgsql AS $days$ BEGIN FOR d IN first..first + count - 1 LOOP EXECUTE format('CREATE TABLE IF NOT EXISTS mws_gate_d%s PARTITION OF mws_gate FOR VALUES FROM (%s) TO (%s)', d, d, d + 1); EXECUTE format('CREATE TABLE IF NOT EXISTS mws_chunk_d%s PARTITION OF mws_chunk FOR VALUES FROM (%s) TO (%s)', d, d, d + 1); END LOOP; RETURN count; END $days$",
    "CREATE OR REPLACE FUNCTION mws_retire(before integer) RETURNS integer LANGUAGE plpgsql AS $retire$ DECLARE dropped integer := 0; part record; BEGIN IF EXISTS (SELECT 1 FROM mws_head WHERE root_day < before) THEN RAISE EXCEPTION 'mws_retire: % sessions still read gates before day %', (SELECT count(*) FROM mws_head WHERE root_day < before), before; END IF; FOR part IN SELECT c.relname FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid WHERE i.inhparent IN ('mws_gate'::regclass, 'mws_chunk'::regclass) AND CAST(substring(c.relname FROM '_d([0-9]+)$') AS integer) < before LOOP EXECUTE format('DROP TABLE %I', part.relname); dropped := dropped + 1; END LOOP; RETURN dropped; END $retire$",
];

const MIGRATIONS: [Migration; 1] = [Migration {
    statements: [crate::sqlite::SCHEMA, SCHEMA_PG],
    adopt: None,
}];

const LAZY_MIGRATIONS: [Migration; 1] = [Migration {
    statements: [crate::sqlite::LAZY_SCHEMA, SCHEMA_PG],
    adopt: None,
}];

#[cfg(not(nanocode_gates_only))]
const HEX_PREFIX: &[u8] = b"\\x";

fn nibble(digit: u8) -> Result<u8, StoreError> {
    match digit {
        b'0'..=b'9' => Ok(digit - b'0'),
        b'a'..=b'f' => Ok(digit - b'a' + 10),
        b'A'..=b'F' => Ok(digit - b'A' + 10),
        _ => Err(invalid("a bytea column is not hex")),
    }
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn unhex(digits: &[u8]) -> Result<Vec<u8>, StoreError> {
    if !digits.len().is_multiple_of(2) {
        return Err(invalid("a bytea column has an odd number of hex digits"));
    }
    digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[h, l]| Ok((nibble(*h)? << 4) | nibble(*l)?))
        .collect()
}

pub(crate) fn invalid(message: impl Into<String>) -> StoreError {
    StoreError::Backend(message.into())
}

pub(crate) const fn signed(value: u64) -> i64 {
    i64::from_ne_bytes(value.to_ne_bytes())
}

pub(crate) const fn unsigned(value: i64) -> u64 {
    u64::from_ne_bytes(value.to_ne_bytes())
}

pub(crate) fn present<'c>(columns: &[Option<&'c [u8]>], at: usize) -> Result<&'c [u8], StoreError> {
    columns
        .get(at)
        .ok_or_else(|| invalid(format!("a mws row has no column {at}")))?
        .ok_or_else(|| invalid(format!("a mws row's column {at} is NULL")))
}

pub(crate) fn q<'a>(sql: &'static str, params: impl Into<Vec<SqlParam<'a>>>) -> SqlQuery<'a> {
    SqlQuery {
        sql,
        params: params.into(),
    }
}

pub(crate) fn seq_json_list(keys: &[ChunkKey]) -> (Vec<u64>, String) {
    let mut seqs: Vec<u64> = keys.iter().map(|c| c.seq).collect();
    seqs.sort_unstable();
    seqs.dedup();
    let mut list = String::from("[");
    for (at, seq) in seqs.iter().enumerate() {
        if at > 0 {
            list.push(',');
        }
        let _ = write!(list, "{seq}");
    }
    list.push(']');
    (seqs, list)
}

pub(crate) fn map_gate_write_err(error: StoreError) -> GateError {
    match error {
        StoreError::Unadmitted { .. } | StoreError::Queued { .. } => GateError::Backend(
            StoreError::NotCommitted("the gate was never sent".to_owned()),
        ),
        _ => GateError::Uncertain,
    }
}

pub(crate) fn deliver_undone(
    seq: u64,
    undone: Undone<'_>,
    sink: &mut dyn LiveSink,
) -> Result<(), StoreError> {
    match undone {
        Undone::Record(record) => sink.gate(seq, record),
        Undone::Plain(gate) => sink.gate_plain(seq, gate),
    }
}

pub(crate) fn snapshot_suffix<'a>(digest: &'a [u8], prefix: usize) -> Result<&'a [u8], StoreError> {
    digest
        .get(prefix..)
        .ok_or_else(|| invalid("a snapshot row's key is shorter than its session's"))
}

pub(crate) fn rows_of<H: Sql + ?Sized>(host: &H) -> Rows {
    if host.binary_rows() {
        Rows::Binary
    } else {
        Rows::Text
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rows {
    Text,
    Binary,
}

#[cfg(not(nanocode_gates_only))]
impl Rows {
    pub(crate) fn int(self, columns: &[Option<&[u8]>], at: usize) -> Result<i64, StoreError> {
        let bytes = present(columns, at)?;
        match self {
            Self::Binary => <[u8; 8]>::try_from(bytes)
                .map(i64::from_be_bytes)
                .map_err(|_| invalid(format!("a mws row's column {at} is not an int8"))),
            Self::Text => std::str::from_utf8(bytes)
                .ok()
                .and_then(|t| t.parse().ok())
                .ok_or_else(|| invalid(format!("a mws row's column {at} is not an integer"))),
        }
    }

    pub(crate) fn bytes<'c>(
        self,
        columns: &[Option<&'c [u8]>],
        at: usize,
    ) -> Result<std::borrow::Cow<'c, [u8]>, StoreError> {
        let bytes = present(columns, at)?;
        match self {
            Self::Binary => Ok(std::borrow::Cow::Borrowed(bytes)),
            Self::Text => bytes
                .strip_prefix(HEX_PREFIX)
                .ok_or_else(|| invalid(format!("a mws row's column {at} is not hex bytea")))
                .and_then(unhex)
                .map(std::borrow::Cow::Owned),
        }
    }

    pub(crate) fn head(self, columns: &[Option<&[u8]>]) -> Result<Head, StoreError> {
        Ok(Head {
            epoch: unsigned(self.int(columns, 0)?),
            last: unsigned(self.int(columns, 1)?),
            root: unsigned(self.int(columns, 2)?),
            deferred_base: 0,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    #[cfg(not(nanocode_gates_only))]
    Log(Rows),
    Sole(Rows),
    Sqlite(Rows),
}

#[cfg(not(target_family = "wasm"))]
struct SqlRowSource<H: Sql + ?Sized> {
    host: Arc<H>,
    layout: Layout,
}

#[cfg(not(target_family = "wasm"))]
impl<H: Sql + ?Sized + 'static> nanocode_sync::RowSource for SqlRowSource<H> {
    fn read(&self, key: &[u8], out: &mut [u8]) -> bool {
        let mut copied = false;
        let layout = self.layout;
        let fut = async {
            let (sql, hex_key) = match layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => (crate::log::TEMPLATE, None),
                Layout::Sole(Rows::Text) | Layout::Sqlite(Rows::Text) => {
                    (crate::sqlite::HEX.template, Some(hex_encode(key)))
                }
                Layout::Sole(Rows::Binary) | Layout::Sqlite(Rows::Binary) => {
                    (crate::sqlite::RAW.template, None)
                }
            };
            let param = match &hex_key {
                Some(text) => SqlParam::Text(text),
                None => SqlParam::Bytes(key),
            };
            let stmts = [q(sql, vec![param])];
            let mut each = |_: usize, cols: &[Option<&[u8]>]| {
                let body = match layout {
                    #[cfg(not(nanocode_gates_only))]
                    Layout::Log(rows) => rows.bytes(cols, 0)?,
                    Layout::Sole(rows) | Layout::Sqlite(rows) => {
                        crate::sqlite::blob(rows, cols, 0)?
                    }
                };
                if body.len() == out.len() {
                    out.copy_from_slice(&body);
                    copied = true;
                }
                Ok(())
            };
            self.host
                .stream(
                    SqlAccess::Read,
                    Settle::Durable,
                    "mws_row_read",
                    &stmts,
                    &mut each,
                )
                .await
        };
        nanocode_platform::block_on(fut).is_ok() && copied
    }

    fn read_many(
        &self,
        keys: &[&[u8]],
        lens: &[usize],
        sink: &mut (dyn FnMut(usize, Vec<u8>) + Send),
    ) -> bool {
        if keys.is_empty() {
            return true;
        }
        let layout = self.layout;
        let mut count = 0_usize;
        let fut = async {
            match layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(rows) => {
                    let mut by_key: std::collections::HashMap<&[u8], Vec<usize>> =
                        std::collections::HashMap::with_capacity(keys.len());
                    for (idx, &k) in keys.iter().enumerate() {
                        by_key.entry(k).or_default().push(idx);
                    }
                    let stmts = [q(
                        crate::log::SNAPSHOT_ROWS_BY_KEYS,
                        vec![SqlParam::BytesArray(keys)],
                    )];
                    let mut each = |_: usize, cols: &[Option<&[u8]>]| {
                        let (key, body) = (rows.bytes(cols, 0)?, rows.bytes(cols, 1)?);
                        if let Some(indices) = by_key.get(key.as_ref()) {
                            for &idx in indices {
                                if body.len() == lens[idx] {
                                    sink(idx, body.as_ref().to_vec());
                                    count += 1;
                                }
                            }
                        }
                        Ok(())
                    };
                    self.host
                        .stream(
                            SqlAccess::Read,
                            Settle::Durable,
                            "mws_row_read_many",
                            &stmts,
                            &mut each,
                        )
                        .await
                }
                Layout::Sole(rows) | Layout::Sqlite(rows) => {
                    let hex_keys: Vec<String> = match rows {
                        Rows::Text => keys.iter().map(|k| hex_encode(k)).collect(),
                        Rows::Binary => Vec::new(),
                    };
                    let sql = match rows {
                        Rows::Text => crate::sqlite::HEX.template,
                        Rows::Binary => crate::sqlite::RAW.template,
                    };
                    let stmts: Vec<SqlQuery<'_>> = match rows {
                        Rows::Text => hex_keys
                            .iter()
                            .map(|t| q(sql, vec![SqlParam::Text(t)]))
                            .collect(),
                        Rows::Binary => keys
                            .iter()
                            .map(|&k| q(sql, vec![SqlParam::Bytes(k)]))
                            .collect(),
                    };
                    let mut each = |stmt: usize, cols: &[Option<&[u8]>]| {
                        let body = crate::sqlite::blob(rows, cols, 0)?;
                        if stmt < lens.len() && body.len() == lens[stmt] {
                            sink(stmt, body.into_owned());
                            count += 1;
                        }
                        Ok(())
                    };
                    self.host
                        .stream(
                            SqlAccess::Read,
                            Settle::Durable,
                            "mws_row_read_many",
                            &stmts,
                            &mut each,
                        )
                        .await
                }
            }
        };
        nanocode_platform::block_on(fut).is_ok() && count == keys.len()
    }
}

pub struct SqlGates<H: ?Sized> {
    layout: Layout,
    pub(crate) host: Arc<H>,
    pub(crate) slots: AtomMap<u64, i64>,
    #[cfg(not(nanocode_gates_only))]
    pub(crate) checked: AtomicBool,
    #[cfg(not(nanocode_gates_only))]
    pub(crate) has_partitioned: AtomicU8,
    pub(crate) known_templates: AtomMap<Hash, ()>,
    pub(crate) last_template: Atom<Option<(Hash, Arc<[u8]>)>>,
    pub(crate) deltas: crate::delta::Windows,
    pub(crate) last_stored: AtomMap<u64, u64>,
    pub(crate) spill: AtomicBool,
    #[cfg(not(nanocode_gates_only))]
    pub(crate) retired_log: AtomicBool,
    #[cfg(not(target_family = "wasm"))]
    pub(crate) row_reader: Option<Arc<nanocode_sync::Rows>>,
}

impl<H: ?Sized> SqlGates<H> {
    pub const SCHEMA: Schema = Schema {
        component: FAMILY,
        migrations: &MIGRATIONS,
    };

    #[cfg(not(nanocode_gates_only))]
    pub const LOG_SCHEMA: Schema = Schema {
        component: LOG_FAMILY,
        migrations: &crate::log::MIGRATIONS,
    };
}

impl<H: Sql + ?Sized + 'static> SqlGates<H> {
    fn build(host: Arc<H>, layout: Layout, checked: bool) -> Self {
        #[cfg(nanocode_gates_only)]
        let _ = checked;
        #[cfg(not(target_family = "wasm"))]
        let row_reader = Some(nanocode_sync::Rows::new(Arc::new(SqlRowSource {
            host: Arc::clone(&host),
            layout,
        })));
        Self {
            layout,
            host,
            slots: AtomMap::new(),
            #[cfg(not(nanocode_gates_only))]
            checked: AtomicBool::new(checked),
            #[cfg(not(nanocode_gates_only))]
            has_partitioned: AtomicU8::new(0),
            known_templates: AtomMap::new(),
            last_template: Atom::new(None),
            deltas: AtomMap::new(),
            last_stored: AtomMap::new(),
            spill: AtomicBool::new(false),
            #[cfg(not(nanocode_gates_only))]
            retired_log: AtomicBool::new(false),
            #[cfg(not(target_family = "wasm"))]
            row_reader,
        }
    }

    pub async fn sole(host: Arc<H>) -> Result<Self, StoreError> {
        crate::install_native_external_store();
        if host.dialect() != SqlDialect::Sqlite {
            return Err(invalid("a sole writer's gate layout runs only on SQLite"));
        }
        migrate_format(host.as_ref(), FAMILY, &LAZY_MIGRATIONS).await?;
        crate::sqlite::carry_roots(host.as_ref()).await?;
        let layout = Layout::Sole(rows_of(host.as_ref()));
        Ok(Self::build(host, layout, true))
    }

    #[cfg(not(nanocode_gates_only))]
    pub async fn log(host: Arc<H>) -> Result<Self, StoreError> {
        crate::install_native_external_store();
        if host.dialect() != SqlDialect::Postgres {
            return Err(invalid(
                "the append-only gate log layout runs only on Postgres",
            ));
        }
        let layout = Layout::Log(rows_of(host.as_ref()));
        Ok(Self::build(host, layout, false))
    }

    pub fn reader(host: Arc<H>) -> Result<Self, StoreError> {
        if host.dialect() != SqlDialect::Sqlite {
            return Err(invalid(
                "a gate log reader without migrations runs only on SQLite",
            ));
        }
        let layout = Layout::Sqlite(rows_of(host.as_ref()));
        Ok(Self::build(host, layout, true))
    }
}

impl<H: Sql + ?Sized> SqlGates<H> {
    #[cfg(not(nanocode_gates_only))]
    pub(crate) fn log_rows(&self) -> Result<Rows, StoreError> {
        match self.layout {
            Layout::Log(rows) => Ok(rows),
            Layout::Sole(_) | Layout::Sqlite(_) => Err(invalid(
                "reclaiming below a base runs only on the append-only gate log layout",
            )),
        }
    }

    pub(crate) const fn sole_writer(&self) -> bool {
        matches!(self.layout, Layout::Sole(_))
    }

    pub(crate) const fn sqlite_rows(&self) -> Rows {
        match self.layout {
            #[cfg(not(nanocode_gates_only))]
            Layout::Log(rows) => rows,
            Layout::Sole(rows) | Layout::Sqlite(rows) => rows,
        }
    }

    pub(crate) fn row_source(&self) -> Option<Arc<nanocode_sync::Rows>> {
        if let Some(global) = nanocode_sync::row_source() {
            return Some(Arc::clone(global));
        }
        #[cfg(not(target_family = "wasm"))]
        {
            self.row_reader.clone()
        }
        #[cfg(target_family = "wasm")]
        {
            None
        }
    }

    pub(crate) fn retire_store_rows(&self, key: &[u8], write: &SnapshotRows<'_>) {
        if !crate::sim::retires_rows() {
            return;
        }
        let retire_one = |source: &nanocode_sync::Rows| {
            if write.cleared {
                source.retire_prefix(&[key, &[0]].concat());
            }
            for suffix in write
                .dropped
                .iter()
                .chain(write.rows.iter().map(|(s, _)| s))
            {
                source.retire(&[key, suffix.as_slice()].concat());
            }
        };
        if let Some(global) = nanocode_sync::row_source() {
            retire_one(global);
        }
        #[cfg(not(target_family = "wasm"))]
        if let Some(local) = &self.row_reader {
            retire_one(local);
        }
    }

    pub(crate) async fn stream_noop(
        &self,
        access: SqlAccess,
        settle: Settle,
        operation: &'static str,
        statements: &[SqlQuery<'_>],
    ) -> Result<(), StoreError> {
        let mut sink = |_: usize, _: &[Option<&[u8]>]| Ok(());
        self.host
            .stream(access, settle, operation, statements, &mut sink)
            .await
    }

    pub(crate) fn encode_delta(
        &self,
        key: u64,
        seq: u64,
        gate: &Encoded,
    ) -> Option<crate::delta::Delta> {
        crate::formats::gate_deltas_written().then(|| {
            let whole = (keyframed(seq)
                && !crate::sim::mutated(crate::sim::Mutation::DeltaKeyframeSkipped))
                || (gate.header.kind == Kind::Compaction
                    && !crate::sim::mutated(crate::sim::Mutation::DeltaCompactionChained));
            crate::delta::encode_next(
                &self.deltas,
                key,
                seq,
                whole,
                &gate.bytes,
                gate.plain_bytes
                    .as_ref()
                    .map(|(lvl, buf)| (*lvl, buf.as_slice())),
            )
        })
    }

    pub(crate) fn finish_delta(
        &self,
        key: u64,
        seq: u64,
        landed: bool,
        stored_len: u64,
        delta: Option<crate::delta::Delta>,
    ) {
        if landed {
            self.last_stored.insert(key, stored_len);
        }
        match (landed, delta) {
            (
                true,
                Some(crate::delta::Delta {
                    row,
                    plain: Some(plain),
                }),
            ) => crate::delta::remember(&self.deltas, key, seq, row.is_some(), &plain),
            (_, None) => {}
            _ => {
                self.deltas.remove_if(&key, |_| true);
            }
        }
    }

    fn seal_missing_templates<'a>(
        &self,
        uploads: &'a [(Hash, &'a [u8])],
    ) -> Result<Vec<(&'a Hash, Vec<u8>)>, GateError> {
        let mut missing = Vec::with_capacity(uploads.len());
        for (digest, body) in uploads {
            if self.known_templates.get(digest).is_none() {
                missing.push((
                    digest,
                    Self::sealed_template(body).map_err(GateError::Backend)?,
                ));
            }
        }
        Ok(missing)
    }

    fn remember_templates(&self, missing: &[(&Hash, Vec<u8>)]) {
        for (digest, _) in missing {
            self.known_templates.insert(**digest, ());
        }
    }

    pub async fn carry_roots(&self) -> Result<(), StoreError> {
        crate::sqlite::carry_roots(self.host.as_ref()).await
    }

    pub async fn forget(&self, session: &Session) -> Result<bool, StoreError> {
        match self.layout {
            #[cfg(not(nanocode_gates_only))]
            Layout::Log(_) => self.forget_log(session).await,
            Layout::Sole(_) => self.forget_sqlite(session).await,
            Layout::Sqlite(_) => Err(invalid("this SQLite gate store is not a sole writer")),
        }
    }
}

impl<H: Sql + ?Sized> GateStore for SqlGates<H> {
    fn forget<'a>(&'a self, s: &'a Session) -> StoreFuture<'a, Result<bool, StoreError>> {
        Box::pin(SqlGates::forget(self, s))
    }

    fn keeps_records(&self) -> bool {
        matches!(self.layout, Layout::Sole(_))
    }

    fn put_record<'a>(
        &'a self,
        s: &'a Session,
        b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) => self.put_record_sqlite(s, b).await,
                _ => Err(invalid(
                    "session records live only in the sole writer's gate layout",
                )),
            }
        })
    }

    fn records(&self) -> StoreFuture<'_, Result<Vec<(String, Vec<u8>)>, StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) => self.records_sqlite().await,
                _ => Err(invalid(
                    "session records live only in the sole writer's gate layout",
                )),
            }
        })
    }

    fn keeps_snapshots(&self) -> bool {
        #[cfg(not(nanocode_gates_only))]
        {
            matches!(self.layout, Layout::Sole(_) | Layout::Log(_))
        }
        #[cfg(nanocode_gates_only)]
        {
            matches!(self.layout, Layout::Sole(_))
        }
    }

    fn last_stored_bytes(&self, session: &Session) -> Option<u64> {
        self.last_stored.get(&session.key())
    }

    fn reads_snapshots(&self) -> bool {
        true
    }

    fn put_snapshot<'a>(
        &'a self,
        s: &'a Session,
        b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) => self.put_snapshot_sqlite(s, b).await,
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.put_snapshot_log(s, b).await,
                Layout::Sqlite(_) => Ok(()),
            }
        })
    }

    fn snapshot<'a>(
        &'a self,
        s: &'a Session,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) | Layout::Sqlite(_) => self.snapshot_sqlite(s).await,
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.snapshot_log(s).await,
            }
        })
    }

    fn put_snapshot_rows<'a>(
        &'a self,
        s: &'a Session,
        w: SnapshotRows<'a>,
    ) -> StoreFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) => self.put_snapshot_rows_sqlite(s, w).await,
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.put_snapshot_rows_log(s, w).await,
                Layout::Sqlite(_) => Ok(false),
            }
        })
    }

    fn snapshot_rows<'a>(
        &'a self,
        s: &'a Session,
        sink: &'a mut dyn SnapshotSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) | Layout::Sqlite(_) => self.snapshot_rows_sqlite(s, sink).await,
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.snapshot_rows_log(s, sink).await,
            }
        })
    }

    fn snapshot_rows_and_tip<'a>(
        &'a self,
        s: &'a Session,
        sink: &'a mut dyn SnapshotSink,
    ) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) | Layout::Sqlite(_) => {
                    self.snapshot_rows_and_tip_sqlite(s, sink).await
                }
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.snapshot_rows_and_tip_log(s, sink).await,
            }
        })
    }

    fn keeps_cells(&self) -> bool {
        matches!(self.layout, Layout::Sole(_))
    }

    fn put_cells<'a>(
        &'a self,
        s: &'a Session,
        b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) => {
                    self.put_keyed_sqlite(&cells_key(s), b, "mws_put_cells")
                        .await
                }
                _ => Err(invalid(
                    "Code Mode cell journals live only in the sole writer's gate layout",
                )),
            }
        })
    }

    fn put_cells_many<'a>(
        &'a self,
        entries: &'a [(&'a Session, &'a [u8])],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) => {
                    let keyed: Vec<_> = entries.iter().map(|(s, b)| (cells_key(s), *b)).collect();
                    self.put_keyed_many_sqlite(&keyed, "mws_put_cells_many")
                        .await
                }
                _ => Err(invalid(
                    "Code Mode cell journals live only in the sole writer's gate layout",
                )),
            }
        })
    }

    fn cells<'a>(&'a self, s: &'a Session) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) => self.keyed_sqlite(&cells_key(s), "mws_cells").await,
                _ => Ok(None),
            }
        })
    }

    fn cells_many<'a>(
        &'a self,
        sessions: &'a [Session],
    ) -> StoreFuture<'a, Result<Vec<Option<Vec<u8>>>, StoreError>> {
        Box::pin(async move {
            match self.layout {
                Layout::Sole(_) => {
                    let keys: Vec<_> = sessions.iter().map(cells_key).collect();
                    self.keyed_many_sqlite(&keys, "mws_cells_many").await
                }
                _ => Ok(vec![None; sessions.len()]),
            }
        })
    }

    fn claim<'a>(&'a self, s: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.claim_log(s).await,
                Layout::Sole(_) | Layout::Sqlite(_) => self.claim_sqlite(s).await,
            }
        })
    }

    fn tip<'a>(&'a self, s: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.tip_log(s).await,
                Layout::Sole(_) | Layout::Sqlite(_) => self.tip_sqlite(s).await,
            }
        })
    }

    fn open<'a>(
        &'a self,
        s: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Opened, StoreError>> {
        Box::pin(async move {
            #[cfg(not(nanocode_gates_only))]
            if let Layout::Log(_) = self.layout {
                return self.open_log(s, sink).await;
            }
            let claimed = self.claim(s).await?;
            let stored = if self.sole_writer() {
                self.live_tip_sqlite(s, sink).await
            } else {
                self.live(s, sink).await
            };
            Ok(Opened { claimed, stored })
        })
    }

    fn append<'a>(
        &'a self,
        s: &'a Session,
        h: Head,
        g: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.append_log(s, h, g, &[], &[]).await,
                Layout::Sole(_) | Layout::Sqlite(_) => self.append_sqlite(s, h, g, &[]).await,
            }
        })
    }

    fn append_templated<'a>(
        &'a self,
        s: &'a Session,
        h: Head,
        g: &'a Encoded,
        t: &'a [Hash],
        u: &'a [(Hash, &'a [u8])],
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            #[cfg(not(nanocode_gates_only))]
            if let Layout::Log(_) = self.layout {
                return self.append_log(s, h, g, t, u).await;
            }
            #[cfg(nanocode_gates_only)]
            let _ = t;
            let missing = self.seal_missing_templates(u)?;
            let committed = self.append_sqlite(s, h, g, &missing).await?;
            self.remember_templates(&missing);
            Ok(committed)
        })
    }

    fn next_epoch(&self, current: u64) -> Option<u64> {
        if crate::sim::mutated(crate::sim::Mutation::SqlGateSplit)
            || crate::sim::mutated(crate::sim::Mutation::SqlFenceUnchecked)
            || crate::sim::mutated(crate::sim::Mutation::SqliteDuplicateCommitted)
            || crate::sim::mutated(crate::sim::Mutation::SqliteUncertainRetried)
        {
            return None;
        }
        #[cfg(nanocode_gates_only)]
        let _ = current;
        match self.layout {
            Layout::Sole(_) => Some(1),
            #[cfg(not(nanocode_gates_only))]
            Layout::Log(_) => current.checked_add(1),
            Layout::Sqlite(_) => None,
        }
    }

    fn claim_and_append<'a>(
        &'a self,
        s: &'a Session,
        expected: Head,
        g: &'a Encoded,
        t: &'a [Hash],
        u: &'a [(Hash, &'a [u8])],
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.claim_and_append_log(s, expected, g, t, u).await,
                Layout::Sole(_) => {
                    let missing = self.seal_missing_templates(u)?;
                    let committed = self
                        .claim_and_append_sqlite(s, expected, g, &missing)
                        .await?;
                    self.remember_templates(&missing);
                    Ok(committed)
                }
                Layout::Sqlite(_) => {
                    let claimed = self.claim_sqlite(s).await.map_err(GateError::Backend)?;
                    if claimed.last != expected.last || claimed.root != expected.root {
                        return Err(GateError::Fenced { head: claimed });
                    }
                    let head = Head {
                        deferred_base: expected.deferred_base,
                        ..claimed
                    };
                    self.append_templated(s, head, g, t, u).await
                }
            }
        })
    }

    fn open_live<'a>(
        &'a self,
        s: &'a Session,
        snap: &'a mut dyn SnapshotSink,
        live: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<OpenedLive, StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.open_live_log(s, snap, live).await,
                Layout::Sole(_) | Layout::Sqlite(_) => self.open_live_sqlite(s, snap, live).await,
            }
        })
    }

    fn live<'a>(
        &'a self,
        s: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.live_log(s, sink).await,
                Layout::Sole(_) if crate::sim::mutated(crate::sim::Mutation::SoleLiveTip) => {
                    self.live_tip_sqlite(s, sink).await
                }
                Layout::Sole(_) | Layout::Sqlite(_) => self.live_sqlite(s, sink).await,
            }
        })
    }

    fn live_after<'a>(
        &'a self,
        s: &'a Session,
        a: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.live_after_log(s, a, sink).await,
                Layout::Sole(_) | Layout::Sqlite(_) => self.live_after_sqlite(s, a, sink).await,
            }
        })
    }

    fn live_range<'a>(
        &'a self,
        s: &'a Session,
        a: u64,
        u: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.live_range_log(s, a, u, sink).await,
                Layout::Sole(_) | Layout::Sqlite(_) => {
                    self.live_range_sqlite(s, a, Some(u), sink).await
                }
            }
        })
    }

    fn gates_after<'a>(
        &'a self,
        s: &'a Session,
        a: u64,
        l: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.gates_after_log(s, a, l, sink).await,
                Layout::Sole(_) | Layout::Sqlite(_) => self.gates_after_sqlite(s, a, l, sink).await,
            }
        })
    }

    fn session_tips(&self) -> StoreFuture<'_, Result<Option<Vec<(String, u64)>>, StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.session_tips_log().await.map(Some),
                Layout::Sole(_) | Layout::Sqlite(_) => self.session_tips_sqlite().await.map(Some),
            }
        })
    }

    fn chunks<'a>(
        &'a self,
        s: &'a Session,
        k: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.chunks_log(s, k, sink).await,
                Layout::Sole(_) | Layout::Sqlite(_) => self.chunks_sqlite(s, k, sink).await,
            }
        })
    }

    fn template<'a>(&'a self, d: &'a Hash) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(async move {
            let last = self.last_template.read(|last| {
                last.as_ref()
                    .filter(|(known, _)| known == d)
                    .map(|(_, body)| body.to_vec())
            });
            if last.is_some() {
                return Ok(last);
            }
            let body = match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.template_log(d).await?,
                Layout::Sole(_) | Layout::Sqlite(_) => self.template_sqlite(d).await?,
            };
            if let Some(body) = &body {
                self.last_template
                    .set(Some((*d, Arc::from(body.as_slice()))));
            }
            Ok(body)
        })
    }

    fn put_template<'a>(
        &'a self,
        d: &'a Hash,
        b: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            match self.layout {
                #[cfg(not(nanocode_gates_only))]
                Layout::Log(_) => self.put_template_log(d, b).await,
                Layout::Sole(_) | Layout::Sqlite(_) => self.put_template_sqlite(d, b).await,
            }
        })
    }
}
