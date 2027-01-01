use crate::{LogQueryError, ProjectedBatch, SCHEMA, ScopeMeta, sim};
use nanocode_durability_core::{Settle, Sql, SqlDialect, SqlStatement, migrate_format};
use std::sync::OnceLock;

type Dialects = [&'static str; 2];

const CURSOR_TABLE: Dialects = [
    "CREATE TABLE IF NOT EXISTS nanocode_log_cursor (part INTEGER NOT NULL, reader TEXT NOT NULL, pos INTEGER NOT NULL, PRIMARY KEY (part, reader)) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS nanocode_log_cursor (part INTEGER NOT NULL, reader TEXT NOT NULL, pos BIGINT NOT NULL, PRIMARY KEY (part, reader))",
];

const UPSERT_CURSOR: Dialects = [
    "INSERT INTO nanocode_log_cursor (part, reader, pos) VALUES (CAST(?1 AS INTEGER), ?2, CAST(?3 AS INTEGER)) ON CONFLICT (part, reader) DO UPDATE SET pos = MAX(pos, excluded.pos)",
    "INSERT INTO nanocode_log_cursor (part, reader, pos) VALUES (CAST($1::text AS INTEGER), $2::text, CAST($3::text AS BIGINT)) ON CONFLICT (part, reader) DO UPDATE SET pos = GREATEST(nanocode_log_cursor.pos, EXCLUDED.pos)",
];

const SET_SCOPE_META: Dialects = [
    "INSERT INTO nanocode_log_scopes (scope, tenant, kind, excluded, updated_at_ms) VALUES (?1, ?2, ?3, CAST(?4 AS INTEGER), CAST(?5 AS INTEGER)) ON CONFLICT(scope) DO UPDATE SET tenant = excluded.tenant, kind = excluded.kind, excluded = excluded.excluded, updated_at_ms = MAX(nanocode_log_scopes.updated_at_ms, excluded.updated_at_ms)",
    "INSERT INTO nanocode_log_scopes (scope, tenant, kind, excluded, updated_at_ms) VALUES ($1::text, $2::text, $3::text, $4::boolean, CAST($5::text AS BIGINT)) ON CONFLICT (scope) DO UPDATE SET tenant = EXCLUDED.tenant, kind = EXCLUDED.kind, excluded = EXCLUDED.excluded, updated_at_ms = GREATEST(nanocode_log_scopes.updated_at_ms, EXCLUDED.updated_at_ms)",
];

const SYNC_SESSION_META: Dialects = [
    "UPDATE nanocode_log_sessions SET tenant = ?2, kind = ?3, excluded = CAST(?4 AS INTEGER), updated_at_ms = MAX(updated_at_ms, CAST(?5 AS INTEGER)) WHERE scope = ?1",
    "UPDATE nanocode_log_sessions SET tenant = $2::text, kind = $3::text, excluded = $4::boolean, updated_at_ms = GREATEST(updated_at_ms, CAST($5::text AS BIGINT)) WHERE scope = $1::text",
];

const SYNC_TURNS_META: Dialects = [
    "UPDATE nanocode_log_turns SET tenant = ?2, scope_kind = ?3, excluded = CAST(?4 AS INTEGER) WHERE scope = ?1 AND (tenant <> ?2 OR scope_kind <> ?3 OR excluded <> CAST(?4 AS INTEGER))",
    "UPDATE nanocode_log_turns SET tenant = $2::text, scope_kind = $3::text, excluded = $4::boolean WHERE scope = $1::text AND (tenant <> $2::text OR scope_kind <> $3::text OR excluded <> $4::boolean)",
];

const SYNC_EVENTS_META: Dialects = [
    "UPDATE nanocode_log_events SET tenant = ?2, scope_kind = ?3, excluded = CAST(?4 AS INTEGER) WHERE scope = ?1 AND (tenant <> ?2 OR scope_kind <> ?3 OR excluded <> CAST(?4 AS INTEGER))",
    "UPDATE nanocode_log_events SET tenant = $2::text, scope_kind = $3::text, excluded = $4::boolean WHERE scope = $1::text AND (tenant <> $2::text OR scope_kind <> $3::text OR excluded <> $4::boolean)",
];

const ENSURE_EVENT_PARTITIONS_PG: &str = "SELECT nanocode_log_ensure_event_partitions(CAST($1::text AS BIGINT), CAST($2::text AS BIGINT), CAST($3::text AS BIGINT))";

#[derive(Clone, Copy)]
enum BatchTable {
    Scopes = 0,
    Sessions = 1,
    Turns = 2,
    Events = 3,
}

const TABLE_SPECS: [(&str, &str); 4] = [
    (
        "nanocode_log_scopes",
        "scope,tenant,kind,excluded:b,updated_at_ms:q",
    ),
    (
        "nanocode_log_sessions",
        "scope,tenant:T,kind:K,excluded:b,parent_scope,title,harness,model,turn_count:q,event_count:q,first_at_ms:q,updated_at_ms:q",
    ),
    (
        "nanocode_log_turns",
        "scope,turn_id,tenant:T,scope_kind:K,excluded:B,seq:q,status,outcome,actor,prompt,response,started_at_ms:q,ended_at_ms:q",
    ),
    (
        "nanocode_log_events",
        "scope,seq:q,ordinal:i,tenant:T,scope_kind:K,excluded:B,turn_id,kind,tool,call_id,status,text,payload,at_ms:q",
    ),
];

fn select_expr(name: &str, kind: &str, pg: bool, lookup: bool) -> String {
    let raw = if pg {
        format!("x.{name}")
    } else {
        format!("json_extract(value, '$.{name}')")
    };
    match kind {
        "" => raw,
        "i" | "q" if pg => raw,
        "i" | "q" => format!("CAST({raw} AS INTEGER)"),
        "T" if lookup => format!("COALESCE(NULLIF({raw}, ''), s.tenant, '')"),
        "K" if lookup => format!("COALESCE(NULLIF({raw}, ''), s.kind, '')"),
        "T" | "K" => format!("COALESCE({raw}, '')"),
        "b" | "B" => {
            let scope_first = kind == "B";
            match (pg, lookup, scope_first) {
                (true, false, _) => format!("COALESCE({raw}, FALSE)"),
                (true, true, true) => format!("COALESCE(s.excluded, {raw}, FALSE)"),
                (true, true, false) => format!("COALESCE({raw}, s.excluded, FALSE)"),
                (false, false, _) => format!("CASE WHEN {raw} THEN 1 ELSE 0 END"),
                (false, true, true) => {
                    format!("CASE WHEN COALESCE(s.excluded, {raw}, 0) THEN 1 ELSE 0 END")
                }
                (false, true, false) => {
                    format!("CASE WHEN COALESCE({raw}, s.excluded, 0) THEN 1 ELSE 0 END")
                }
            }
        }
        _ => raw,
    }
}

fn non_empty_sets(tbl: &str, ex: &str, cols: &[&str]) -> String {
    cols.iter()
        .map(|c| format!("{c} = CASE WHEN {ex}.{c} <> '' THEN {ex}.{c} ELSE {tbl}.{c} END"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn build_batch_sql(table: BatchTable, dialect: SqlDialect, guarded: bool, lookup: bool) -> String {
    let pg = dialect == SqlDialect::Postgres;
    let (tbl, spec) = TABLE_SPECS[table as usize];
    let lookup = lookup && !matches!(table, BatchTable::Scopes);
    let cols: Vec<(&str, &str)> = spec
        .split(',')
        .map(|item| item.split_once(':').unwrap_or((item, "")))
        .collect();
    let col_names = cols.iter().map(|(c, _)| *c).collect::<Vec<_>>().join(", ");
    let selects = cols
        .iter()
        .map(|(c, k)| select_expr(c, k, pg, lookup))
        .collect::<Vec<_>>()
        .join(", ");
    let from = if pg {
        let defs = cols
            .iter()
            .map(|(c, k)| {
                let ty = match *k {
                    "b" | "B" => "BOOLEAN",
                    "i" => "INTEGER",
                    "q" => "BIGINT",
                    _ => "TEXT",
                };
                format!("{c} {ty}")
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("jsonb_to_recordset($1::jsonb) AS x({defs})")
    } else {
        "json_each(?1)".to_owned()
    };
    let join = match (lookup, pg) {
        (false, _) => "",
        (true, true) => " LEFT JOIN nanocode_log_scopes s ON s.scope = x.scope",
        (true, false) => {
            " LEFT JOIN nanocode_log_scopes s ON s.scope = json_extract(value, '$.scope')"
        }
    };
    let where_clause = match (pg, guarded) {
        (true, true) => {
            " WHERE COALESCE((SELECT pos FROM nanocode_log_cursor WHERE part = CAST($2::text AS INTEGER) AND reader = $3::text), 0) < CAST($4::text AS BIGINT)"
        }
        (false, true) => {
            " WHERE COALESCE((SELECT pos FROM nanocode_log_cursor WHERE part = CAST(?2 AS INTEGER) AND reader = ?3), 0) < CAST(?4 AS INTEGER)"
        }
        (false, false) => " WHERE true",
        (true, false) => "",
    };
    let (ex, min_fn, max_fn) = if pg {
        ("EXCLUDED", "LEAST", "GREATEST")
    } else {
        ("excluded", "MIN", "MAX")
    };
    let conflict = match table {
        BatchTable::Scopes => format!(
            " ON CONFLICT (scope) DO UPDATE SET updated_at_ms = {max_fn}({tbl}.updated_at_ms, {ex}.updated_at_ms) WHERE {tbl}.updated_at_ms < {ex}.updated_at_ms"
        ),
        BatchTable::Sessions => format!(
            " ON CONFLICT (scope) DO UPDATE SET {}, parent_scope = COALESCE({ex}.parent_scope, {tbl}.parent_scope), {}, turn_count = {tbl}.turn_count + {ex}.turn_count, event_count = {tbl}.event_count + {ex}.event_count, first_at_ms = CASE WHEN {tbl}.first_at_ms = 0 THEN {ex}.first_at_ms WHEN {ex}.first_at_ms = 0 THEN {tbl}.first_at_ms ELSE {min_fn}({tbl}.first_at_ms, {ex}.first_at_ms) END, updated_at_ms = {max_fn}({tbl}.updated_at_ms, {ex}.updated_at_ms)",
            non_empty_sets(tbl, ex, &["tenant", "kind"]),
            non_empty_sets(tbl, ex, &["title", "harness", "model"]),
        ),
        BatchTable::Turns => {
            let concat_resp = if pg {
                format!("left({tbl}.response || {ex}.response, 65536)")
            } else {
                format!("{tbl}.response || {ex}.response")
            };
            format!(
                " ON CONFLICT (scope, turn_id) DO UPDATE SET {}, seq = CASE WHEN {tbl}.seq = 0 THEN {ex}.seq ELSE {tbl}.seq END, {}, response = CASE WHEN {ex}.response <> '' THEN CASE WHEN {tbl}.response = '' THEN {ex}.response ELSE {concat_resp} END ELSE {tbl}.response END, started_at_ms = CASE WHEN {tbl}.started_at_ms = 0 THEN {ex}.started_at_ms ELSE {tbl}.started_at_ms END, ended_at_ms = {max_fn}({tbl}.ended_at_ms, {ex}.ended_at_ms)",
                non_empty_sets(tbl, ex, &["tenant", "scope_kind"]),
                non_empty_sets(tbl, ex, &["status", "outcome", "actor", "prompt"]),
            )
        }
        BatchTable::Events if pg => {
            " ON CONFLICT (scope, seq, ordinal, at_ms) DO NOTHING".to_owned()
        }
        BatchTable::Events => " ON CONFLICT(scope, seq, ordinal) DO NOTHING".to_owned(),
    };
    format!(
        "INSERT INTO {tbl} ({col_names}) SELECT {selects} FROM {from}{join}{where_clause}{conflict}"
    )
}

fn batch_sql(table: BatchTable, dialect: SqlDialect, guarded: bool, lookup: bool) -> &'static str {
    static CACHE: [OnceLock<String>; 32] = [const { OnceLock::new() }; 32];
    let idx = (table as usize) * 8
        + usize::from(dialect == SqlDialect::Postgres) * 4
        + usize::from(guarded) * 2
        + usize::from(lookup);
    CACHE[idx]
        .get_or_init(|| build_batch_sql(table, dialect, guarded, lookup))
        .as_str()
}

pub struct LogIndexWriter;

impl LogIndexWriter {
    pub async fn migrate(sql: &dyn Sql) -> Result<(), LogQueryError> {
        migrate_format(sql, SCHEMA.component, SCHEMA.migrations).await?;
        let cursor = [SqlStatement {
            sql: sql.dialect().pick(&CURSOR_TABLE),
            params: Vec::new(),
        }];
        sql.write(Settle::Durable, "log_query.cursor_table", &cursor)
            .await?;
        Ok(())
    }

    pub async fn ensure_event_partitions(
        sql: &dyn Sql,
        start_ms: i64,
        end_ms: i64,
        step_ms: i64,
    ) -> Result<(), LogQueryError> {
        if sql.dialect() != SqlDialect::Postgres {
            return Ok(());
        }
        let (start, end, step) = (
            start_ms.to_string(),
            end_ms.to_string(),
            step_ms.to_string(),
        );
        let stmt = [SqlStatement {
            sql: ENSURE_EVENT_PARTITIONS_PG,
            params: vec![start.as_str(), end.as_str(), step.as_str()],
        }];
        sql.write(Settle::Durable, "log_query.ensure_event_partitions", &stmt)
            .await?;
        Ok(())
    }

    pub async fn flush_batch(sql: &dyn Sql, batch: &ProjectedBatch) -> Result<(), LogQueryError> {
        Self::flush_inner(sql, batch, None).await
    }

    pub async fn flush_batch_at(
        sql: &dyn Sql,
        batch: &ProjectedBatch,
        part: u32,
        reader: &str,
        pos: u64,
    ) -> Result<(), LogQueryError> {
        if sim::mutated(sim::Mutation::ReplayNonIdempotent) {
            Self::flush_batch(sql, batch).await?;
            return write_cursor(sql, part, reader, pos).await;
        }
        Self::flush_inner(sql, batch, Some((part, reader, pos))).await
    }

    async fn flush_inner(
        sql: &dyn Sql,
        batch: &ProjectedBatch,
        cursor: Option<(u32, &str, u64)>,
    ) -> Result<(), LogQueryError> {
        let dialect = sql.dialect();
        if batch.is_empty() {
            if let Some((part, reader, pos)) = cursor {
                write_cursor(sql, part, reader, pos).await?;
            }
            return Ok(());
        }
        let encoded = [
            (
                BatchTable::Scopes,
                false,
                (!batch.scopes.is_empty())
                    .then(|| encode_json(&batch.scopes.values().collect::<Vec<_>>()))
                    .transpose()?,
            ),
            (
                BatchTable::Sessions,
                batch.sessions.values().any(|r| r.tenant.is_empty()),
                (!batch.sessions.is_empty())
                    .then(|| encode_json(&batch.sessions.values().collect::<Vec<_>>()))
                    .transpose()?,
            ),
            (
                BatchTable::Turns,
                batch.turns.values().any(|r| r.tenant.is_empty()),
                (!batch.turns.is_empty())
                    .then(|| encode_json(&batch.turns.values().collect::<Vec<_>>()))
                    .transpose()?,
            ),
            (
                BatchTable::Events,
                batch.events.iter().any(|r| r.tenant.is_empty()),
                (!batch.events.is_empty())
                    .then(|| encode_json(&batch.events))
                    .transpose()?,
            ),
        ];
        let (part_s, reader_s, pos_s) = cursor
            .map(|(part, reader, pos)| (part.to_string(), reader, pos.to_string()))
            .unwrap_or_default();
        let guarded = cursor.is_some();
        let mut statements = Vec::with_capacity(5);
        for (table, lookup, json) in &encoded {
            if let Some(json) = json {
                statements.push(SqlStatement {
                    sql: batch_sql(*table, dialect, guarded, *lookup),
                    params: if guarded {
                        vec![json.as_str(), part_s.as_str(), reader_s, pos_s.as_str()]
                    } else {
                        vec![json.as_str()]
                    },
                });
            }
        }
        if guarded {
            statements.push(SqlStatement {
                sql: dialect.pick(&UPSERT_CURSOR),
                params: vec![part_s.as_str(), reader_s, pos_s.as_str()],
            });
        }
        sql.write(Settle::Ordered, "log_query.flush_batch", &statements)
            .await?;
        Ok(())
    }

    pub async fn set_scope_meta(
        sql: &dyn Sql,
        scope: &str,
        meta: &ScopeMeta,
        updated_at_ms: i64,
    ) -> Result<(), LogQueryError> {
        let dialect = sql.dialect();
        let excluded = match (dialect, meta.excluded) {
            (SqlDialect::Postgres, true) => "true",
            (SqlDialect::Postgres, false) => "false",
            (SqlDialect::Sqlite, true) => "1",
            (SqlDialect::Sqlite, false) => "0",
        };
        let updated = updated_at_ms.to_string();
        let p5 = [scope, &meta.tenant, &meta.kind, excluded, &updated];
        let statements = [
            SqlStatement {
                sql: dialect.pick(&SET_SCOPE_META),
                params: p5.to_vec(),
            },
            SqlStatement {
                sql: dialect.pick(&SYNC_SESSION_META),
                params: p5.to_vec(),
            },
            SqlStatement {
                sql: dialect.pick(&SYNC_TURNS_META),
                params: p5[..4].to_vec(),
            },
            SqlStatement {
                sql: dialect.pick(&SYNC_EVENTS_META),
                params: p5[..4].to_vec(),
            },
        ];
        sql.write(Settle::Durable, "log_query.set_scope_meta", &statements)
            .await?;
        Ok(())
    }
}

async fn write_cursor(
    sql: &dyn Sql,
    part: u32,
    reader: &str,
    pos: u64,
) -> Result<(), LogQueryError> {
    let (part_s, pos_s) = (part.to_string(), pos.to_string());
    let stmt = [SqlStatement {
        sql: sql.dialect().pick(&UPSERT_CURSOR),
        params: vec![part_s.as_str(), reader, pos_s.as_str()],
    }];
    sql.write(Settle::Ordered, "log_query.flush_batch", &stmt)
        .await?;
    Ok(())
}

fn encode_json<T: serde::Serialize + ?Sized>(value: &T) -> Result<String, LogQueryError> {
    serde_json::to_string(value)
        .map_err(|error| LogQueryError::Decode(format!("serialize projection batch: {error}")))
}
