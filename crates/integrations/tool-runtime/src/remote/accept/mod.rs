mod registry;

use std::sync::Arc;

use nanocode_durability_core::{Migrated, Migration, Sql, SqlRow, SqlStatement, StoreError};

use crate::embedded::HostFuture;
use crate::remote::{Carried, RemoteBarrier, RemoteReply};

pub use registry::{
    Acceptor, AcceptorOptions, AcceptorRoute, Attached, Binding, NOT_ANSWERED, NOT_CONNECTED,
    NOT_RECORDED, Refusal, ResolveKey,
};

pub struct PendingRequest {
    pub id: u64,
    pub key: String,
    pub runtime: String,
    pub session_id: String,
    pub call_id: String,
    pub turn_id: Option<String>,
    pub reply: Option<RemoteReply>,
}

pub trait HandRequests: Send + Sync + 'static {
    fn sent<'a>(&'a self, request: &'a PendingRequest) -> HostFuture<'a, Result<(), String>>;
    fn sent_after<'a>(
        &'a self,
        request: &'a PendingRequest,
        barrier: &'a dyn RemoteBarrier,
    ) -> HostFuture<'a, Result<(), String>> {
        Box::pin(async move {
            barrier.settle().await?;
            self.sent(request).await
        })
    }
    fn replied<'a>(
        &'a self,
        key: &'a str,
        runtime: &'a str,
        id: u64,
        reply: &'a RemoteReply,
    ) -> HostFuture<'a, Result<(), String>>;
    fn rider(&self, _key: &str, _runtime: &str, _id: u64, _reply: &RemoteReply) -> Option<Carried> {
        None
    }
    fn pending<'a>(
        &'a self,
        key: &'a str,
        runtime: &'a str,
    ) -> HostFuture<'a, Result<Vec<u64>, String>>;
    fn find<'a>(
        &'a self,
        session_id: &'a str,
        call_id: &'a str,
    ) -> HostFuture<'a, Result<Option<PendingRequest>, String>>;
    fn settle<'a>(&'a self, session_id: &'a str) -> HostFuture<'a, Result<(), String>>;
}

type Dialects = [&'static str; 2];

const CREATE: [&str; 2] = [
    "CREATE TABLE IF NOT EXISTS nanocode_hand_requests (session_id TEXT NOT NULL, call_id TEXT NOT NULL, id TEXT NOT NULL, key TEXT NOT NULL, runtime TEXT NOT NULL, turn_id TEXT NOT NULL, reply TEXT, PRIMARY KEY (session_id, call_id))",
    "CREATE INDEX IF NOT EXISTS nanocode_hand_requests_runtime ON nanocode_hand_requests (key, runtime)",
];
const COMPONENT: &str = "hand_requests";
const TABLE: Migration = Migration {
    statements: [&CREATE, &CREATE],
    adopt: None,
};
const SENT: Dialects = [
    "INSERT INTO nanocode_hand_requests (session_id, call_id, id, key, runtime, turn_id, reply) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL) ON CONFLICT (session_id, call_id) DO UPDATE SET id = excluded.id, key = excluded.key, runtime = excluded.runtime, turn_id = excluded.turn_id, reply = NULL",
    "INSERT INTO nanocode_hand_requests (session_id, call_id, id, key, runtime, turn_id, reply) VALUES ($1::text, $2::text, $3::text, $4::text, $5::text, $6::text, NULL) ON CONFLICT (session_id, call_id) DO UPDATE SET id = excluded.id, key = excluded.key, runtime = excluded.runtime, turn_id = excluded.turn_id, reply = NULL",
];
const REPLIED: Dialects = [
    "UPDATE nanocode_hand_requests SET reply = ?4 WHERE key = ?1 AND runtime = ?2 AND id = ?3 AND reply IS NULL",
    "UPDATE nanocode_hand_requests SET reply = $4::text WHERE key = $1::text AND runtime = $2::text AND id = $3::text AND reply IS NULL",
];
const PENDING: Dialects = [
    "SELECT id FROM nanocode_hand_requests WHERE key = ?1 AND runtime = ?2 AND reply IS NULL",
    "SELECT id FROM nanocode_hand_requests WHERE key = $1::text AND runtime = $2::text AND reply IS NULL",
];
const FIND: Dialects = [
    "SELECT id, key, runtime, turn_id, reply FROM nanocode_hand_requests WHERE session_id = ?1 AND call_id = ?2",
    "SELECT id, key, runtime, turn_id, reply FROM nanocode_hand_requests WHERE session_id = $1::text AND call_id = $2::text",
];
const SETTLE: Dialects = [
    "DELETE FROM nanocode_hand_requests WHERE session_id = ?1",
    "DELETE FROM nanocode_hand_requests WHERE session_id = $1::text",
];

pub struct SqlRequests {
    host: Arc<dyn Sql>,
}

fn col(row: &SqlRow, idx: usize) -> Result<&str, String> {
    row.get(idx)
        .and_then(Option::as_deref)
        .ok_or_else(|| format!("hand request row lacks column {idx}"))
}
fn parse_id(text: &str) -> Result<u64, String> {
    text.parse()
        .map_err(|_| format!("hand request id '{text}' is not a u64"))
}
fn json_err(e: serde_json::Error) -> String {
    format!("hand request JSON: {e}")
}

impl SqlRequests {
    #[must_use]
    pub fn new(host: Arc<dyn Sql>, migrated: &Migrated) -> Self {
        migrated.assert_opens(COMPONENT, &[TABLE]);
        Self { host }
    }
    pub const SCHEMA: nanocode_durability_core::Schema = nanocode_durability_core::Schema {
        component: COMPONENT,
        migrations: &[TABLE],
    };
    pub async fn migrate(host: &dyn Sql) -> Result<Migrated, StoreError> {
        Migrated::migrate(host, COMPONENT, &[TABLE]).await
    }
    pub async fn check(host: &dyn Sql) -> Result<Migrated, StoreError> {
        Migrated::check(host, COMPONENT, &[TABLE]).await
    }

    async fn run(
        &self,
        op: &'static str,
        stmt: &Dialects,
        params: Vec<&str>,
    ) -> Result<Vec<SqlRow>, String> {
        let stmts = [SqlStatement {
            sql: self.host.dialect().pick(stmt),
            params,
        }];
        self.host
            .transaction(op, &stmts)
            .await
            .map_err(|e| e.to_string())?
            .pop()
            .ok_or_else(|| format!("SQL host answered no result for {op}"))
    }

    fn carry(&self, stmt: &Dialects, params: Vec<String>) -> Carried {
        Carried {
            host: Arc::as_ptr(&self.host).cast::<()>() as usize,
            statements: vec![(self.host.dialect().pick(stmt), params)],
        }
    }
}

fn sent_params(req: &PendingRequest) -> Result<Vec<String>, String> {
    Ok(vec![
        req.session_id.clone(),
        req.call_id.clone(),
        req.id.to_string(),
        req.key.clone(),
        req.runtime.clone(),
        serde_json::to_string(&req.turn_id).map_err(json_err)?,
    ])
}

impl HandRequests for SqlRequests {
    fn sent_after<'a>(
        &'a self,
        req: &'a PendingRequest,
        barrier: &'a dyn RemoteBarrier,
    ) -> HostFuture<'a, Result<(), String>> {
        Box::pin(async move {
            if barrier.carry(self.carry(&SENT, sent_params(req)?)).await? {
                return Ok(());
            }
            self.sent(req).await
        })
    }
    fn sent<'a>(&'a self, req: &'a PendingRequest) -> HostFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let owned = sent_params(req)?;
            let params: Vec<&str> = owned.iter().map(String::as_str).collect();
            self.run("hand_request_sent", &SENT, params).await.map(drop)
        })
    }
    fn replied<'a>(
        &'a self,
        key: &'a str,
        runtime: &'a str,
        id: u64,
        reply: &'a RemoteReply,
    ) -> HostFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let (id, reply) = (
                id.to_string(),
                serde_json::to_string(reply).map_err(json_err)?,
            );
            self.run(
                "hand_request_replied",
                &REPLIED,
                vec![key, runtime, &id, &reply],
            )
            .await
            .map(drop)
        })
    }
    fn rider(&self, key: &str, runtime: &str, id: u64, reply: &RemoteReply) -> Option<Carried> {
        let reply = serde_json::to_string(reply).ok()?;
        Some(self.carry(
            &REPLIED,
            vec![key.to_owned(), runtime.to_owned(), id.to_string(), reply],
        ))
    }
    fn pending<'a>(
        &'a self,
        key: &'a str,
        runtime: &'a str,
    ) -> HostFuture<'a, Result<Vec<u64>, String>> {
        Box::pin(async move {
            self.run("hand_requests_pending", &PENDING, vec![key, runtime])
                .await?
                .iter()
                .map(|r| parse_id(col(r, 0)?))
                .collect()
        })
    }
    fn find<'a>(
        &'a self,
        session_id: &'a str,
        call_id: &'a str,
    ) -> HostFuture<'a, Result<Option<PendingRequest>, String>> {
        Box::pin(async move {
            let rows = self
                .run("hand_request_find", &FIND, vec![session_id, call_id])
                .await?;
            let Some(row) = rows.first() else {
                return Ok(None);
            };
            let reply = row
                .get(4)
                .and_then(Option::as_deref)
                .map(serde_json::from_str)
                .transpose()
                .map_err(json_err)?;
            Ok(Some(PendingRequest {
                id: parse_id(col(row, 0)?)?,
                key: col(row, 1)?.to_owned(),
                runtime: col(row, 2)?.to_owned(),
                session_id: session_id.to_owned(),
                call_id: call_id.to_owned(),
                turn_id: serde_json::from_str(col(row, 3)?).map_err(json_err)?,
                reply,
            }))
        })
    }
    fn settle<'a>(&'a self, session_id: &'a str) -> HostFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.run("hand_requests_settle", &SETTLE, vec![session_id])
                .await
                .map(drop)
        })
    }
}
