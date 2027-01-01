use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nanocode_platform::Revisioned;
use nanocode_sync::Atom;
use nanocode_tempo::{Address, hex};
use serde::{Deserialize, Serialize};

use super::accounts;
use super::error::Fault;
use super::session::channel::{Hash, parse_hash};
use super::session::wire::{ChannelDescriptor, SettlementRoute};
use super::sim::{Mutation, mutated};

mod sqlite;

const DATABASE_FILE: &str = "channels.db";
const DOCUMENT_VERSION: u32 = 1;
const ACTIVE: &str = "active";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredChannelEntry {
    pub(crate) channel_id: Hash,
    pub(crate) cumulative_amount: u128,
    pub(crate) deposit: u128,
    pub(crate) descriptor: ChannelDescriptor,
    pub(crate) settlement_route: Option<SettlementRoute>,
    pub(crate) escrow: Address,
    pub(crate) chain_id: u64,
    pub(crate) opened: bool,
    pub(crate) pending_open: Option<String>,
    pub(crate) origin: Option<String>,
}

impl StoredChannelEntry {
    pub(crate) fn key(&self) -> String {
        match &self.settlement_route {
            Some(r) => format!(
                "{}:{}:{}:{:#x}:{}",
                r.adapter.to_ascii_lowercase(),
                r.recipient.to_ascii_lowercase(),
                r.target_token.to_ascii_lowercase(),
                self.escrow,
                self.chain_id,
            ),
            None => channel_key(
                &self.descriptor.payee,
                &self.descriptor.token,
                self.escrow,
                self.chain_id,
            ),
        }
    }
}

pub(crate) fn channel_key(payee: &str, token: &str, escrow: Address, chain_id: u64) -> String {
    format!(
        "{}:{}:{:#x}:{chain_id}",
        payee.to_ascii_lowercase(),
        token.to_ascii_lowercase(),
        escrow
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreFault {
    Io(String),
    InvalidEntry(String),
}

impl fmt::Display for StoreFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(m) => write!(f, "channel store I/O failed: {m}"),
            Self::InvalidEntry(m) => write!(f, "invalid persisted channel: {m}"),
        }
    }
}

impl std::error::Error for StoreFault {}

impl From<StoreFault> for Fault {
    fn from(e: StoreFault) -> Self {
        Self::Config(format!("channel store failed: {e}"))
    }
}

impl From<std::io::Error> for StoreFault {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

fn io_err(e: impl fmt::Display) -> StoreFault {
    StoreFault::Io(e.to_string())
}

fn inv_err(e: impl fmt::Display) -> StoreFault {
    StoreFault::InvalidEntry(e.to_string())
}

fn origin_mismatch() -> StoreFault {
    StoreFault::InvalidEntry("stored channel origin mismatch".into())
}

fn merged(
    cur: Option<StoredChannelEntry>,
    entry: &StoredChannelEntry,
) -> Result<StoredChannelEntry, StoreFault> {
    let origin = match (cur.as_ref().and_then(|c| c.origin.as_ref()), &entry.origin) {
        (Some(a), Some(b)) if a != b => return Err(origin_mismatch()),
        (Some(a), _) => Some(a.clone()),
        (None, b) => b.clone(),
    };
    let mut out = match cur {
        Some(c) if c.channel_id == entry.channel_id => StoredChannelEntry {
            cumulative_amount: c.cumulative_amount.max(entry.cumulative_amount),
            deposit: c.deposit.max(entry.deposit),
            ..entry.clone()
        },
        _ => entry.clone(),
    };
    out.origin = origin;
    Ok(out)
}

fn spent_advances(rec: Option<u128>, spent: u128) -> bool {
    mutated(Mutation::SpentSaveRegresses) || rec.is_none_or(|r| r <= spent)
}

fn reserved_past(cur: Option<&StoredChannelEntry>, entry: &StoredChannelEntry, base: u128) -> bool {
    !mutated(Mutation::ReserveSkipsCompare)
        && cur.is_some_and(|c| c.channel_id == entry.channel_id && c.cumulative_amount > base)
}

pub fn default_channel_database_path() -> Result<PathBuf, Fault> {
    accounts::default_credentials_path()
        .map(|p| p.with_file_name(DATABASE_FILE))
        .map_err(|e| Fault::Io(e.to_string()))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
    channel_id: String,
    cumulative_amount: String,
    deposit: String,
    descriptor: ChannelDescriptor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settlement_route: Option<SettlementRoute>,
    escrow: String,
    chain_id: u64,
    opened: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_open: Option<String>,
}

impl From<&StoredChannelEntry> for JsonEntry {
    fn from(e: &StoredChannelEntry) -> Self {
        Self {
            origin: e.origin.clone(),
            channel_id: hex::encode_prefixed(e.channel_id),
            cumulative_amount: e.cumulative_amount.to_string(),
            deposit: e.deposit.to_string(),
            descriptor: e.descriptor.clone(),
            settlement_route: e.settlement_route.clone(),
            escrow: format!("{:#x}", e.escrow),
            chain_id: e.chain_id,
            opened: e.opened,
            pending_open: e.pending_open.clone(),
        }
    }
}

impl TryFrom<JsonEntry> for StoredChannelEntry {
    type Error = StoreFault;

    fn try_from(e: JsonEntry) -> Result<Self, StoreFault> {
        fn bad<E: std::fmt::Display>(f: &str) -> impl FnOnce(E) -> StoreFault + '_ {
            move |err| StoreFault::InvalidEntry(format!("invalid {f}: {err}"))
        }
        Ok(Self {
            channel_id: parse_hash(&e.channel_id).map_err(bad("channelId"))?,
            cumulative_amount: e
                .cumulative_amount
                .parse()
                .map_err(bad("cumulativeAmount"))?,
            deposit: e.deposit.parse().map_err(bad("deposit"))?,
            descriptor: e.descriptor,
            settlement_route: e.settlement_route,
            escrow: e.escrow.parse().map_err(bad("escrow"))?,
            chain_id: e.chain_id,
            opened: e.opened,
            pending_open: e.pending_open,
            origin: e.origin,
        })
    }
}

#[derive(Default)]
pub struct MemoryChannelStore {
    entries: Atom<HashMap<String, StoredChannelEntry>>,
    server_spent: Atom<HashMap<String, (Hash, u128, u128)>>,
}

impl MemoryChannelStore {
    fn write(&self, entry: &StoredChannelEntry, base: Option<u128>) -> Result<bool, StoreFault> {
        self.entries.modify(|m| {
            let cur = m.get(&entry.key()).cloned();
            if base.is_some_and(|b| reserved_past(cur.as_ref(), entry, b)) {
                return Ok(false);
            }
            let next = merged(cur, entry)?;
            m.insert(next.key(), next);
            Ok(true)
        })
    }

    fn cum(&self, key: &str, id: &Hash) -> Option<u128> {
        self.entries.read(|m| {
            m.get(key)
                .filter(|e| e.channel_id == *id)
                .map(|e| e.cumulative_amount)
        })
    }

    fn server_spent(&self, key: &str, id: &Hash) -> Option<u128> {
        let cum = self.cum(key, id);
        self.server_spent.read(|m| {
            m.get(key)
                .filter(|(i, _, r)| i == id && Some(*r) == cum)
                .map(|(_, s, _)| *s)
        })
    }

    fn set_server_spent(&self, key: &str, id: &Hash, spent: u128) -> bool {
        let Some(cum) = self.cum(key, id) else {
            return false;
        };
        self.server_spent.update(|m| {
            let cur = m.get(key).filter(|(i, _, _)| i == id).map(|(_, s, _)| *s);
            if !spent_advances(cur, spent) {
                return false;
            }
            m.insert(key.to_owned(), (*id, spent, cum));
            true
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct FileChannelStoreOptions {
    pub namespace: String,
    pub path: Option<PathBuf>,
    pub request_url: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Row {
    channel_id: String,
    version: i64,
    scope_key: Option<String>,
    origin: String,
    request_url: String,
    chain_id: i64,
    escrow_contract: String,
    token: String,
    payee: String,
    payer: String,
    authorized_signer: String,
    salt: String,
    deposit: String,
    cumulative_amount: String,
    challenge_echo: String,
    state: String,
    close_requested_at: i64,
    grace_ready_at: i64,
    created_at: i64,
    last_used_at: i64,
    accepted_cumulative: String,
    server_spent: String,
    session_protocol: String,
    descriptor_json: Option<String>,
    entry_json: Option<String>,
    server_spent_cumulative: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Document {
    version: u32,
    imported: bool,
    channels: Vec<Row>,
}

struct FileStore {
    namespace: String,
    origin: String,
    database: PathBuf,
    document: Revisioned,
    request_url: String,
}

#[derive(Clone)]
pub struct FileChannelStore {
    inner: Arc<FileStore>,
}

impl FileStore {
    fn http_origin(&self) -> Option<String> {
        (self.origin.starts_with("http://") || self.origin.starts_with("https://"))
            .then(|| self.origin.clone())
    }

    fn scoped_key(&self, key: &str) -> String {
        format!("{}\n{key}", self.namespace)
    }

    fn read(&self) -> Result<Document, StoreFault> {
        parse_doc(self.document.path(), self.document.read()?.bytes.as_deref())
    }

    fn change<T>(
        &self,
        mut f: impl FnMut(&mut Document) -> Result<T, StoreFault>,
    ) -> Result<T, StoreFault> {
        self.document.update(|bytes| {
            let mut doc = parse_doc(self.document.path(), bytes)?;
            let out = f(&mut doc)?;
            Ok((Some(serde_json::to_vec(&doc).map_err(inv_err)?), out))
        })
    }

    fn import(&self) -> Result<(), StoreFault> {
        if self.read()?.imported {
            return Ok(());
        }
        self.change(|doc| {
            if doc.imported {
                return Ok(());
            }
            if self.database.exists() {
                for row in import_db(&self.database)? {
                    if !doc
                        .channels
                        .iter()
                        .any(|c| c.channel_id == row.channel_id || c.scope_key == row.scope_key)
                    {
                        doc.channels.push(row);
                    }
                }
            }
            doc.imported = true;
            Ok(())
        })
    }

    fn get(&self, key: &str) -> Result<Option<StoredChannelEntry>, StoreFault> {
        let scope = self.scoped_key(key);
        let doc = self.read()?;
        let Some(r) = doc
            .channels
            .iter()
            .find(|r| r.scope_key.as_deref() == Some(&scope))
        else {
            return Ok(None);
        };
        let chain_id =
            u64::try_from(r.chain_id).map_err(|_| inv_err("chainId must be non-negative"))?;
        let mut entry = match &r.entry_json {
            Some(j) => serde_json::from_str::<JsonEntry>(j).map_err(inv_err)?,
            None => JsonEntry {
                origin: None,
                channel_id: r.channel_id.clone(),
                cumulative_amount: r.cumulative_amount.clone(),
                deposit: r.deposit.clone(),
                descriptor: serde_json::from_str(
                    r.descriptor_json
                        .as_deref()
                        .ok_or_else(|| inv_err("v2 row is missing descriptor_json"))?,
                )
                .map_err(inv_err)?,
                settlement_route: None,
                escrow: r.escrow_contract.clone(),
                chain_id,
                opened: false,
                pending_open: None,
            },
        };
        entry.opened = r.state == ACTIVE;
        entry.origin = entry.origin.or_else(|| self.http_origin());
        entry.try_into().map(Some)
    }

    fn write(&self, entry: &StoredChannelEntry, base: Option<u128>) -> Result<bool, StoreFault> {
        let scope = self.scoped_key(&entry.key());
        self.change(|doc| {
            let cur: Option<StoredChannelEntry> = doc
                .channels
                .iter()
                .find(|r| r.scope_key.as_deref() == Some(&scope))
                .and_then(|r| r.entry_json.as_deref())
                .map(|j| {
                    serde_json::from_str::<JsonEntry>(j)
                        .map_err(inv_err)?
                        .try_into()
                })
                .transpose()?;
            if base.is_some_and(|b| reserved_past(cur.as_ref(), entry, b)) {
                return Ok(false);
            }
            let mut entry = entry.clone();
            if let Some(orig) = self.http_origin() {
                if entry.origin.as_ref().is_some_and(|e| *e != orig) {
                    return Err(origin_mismatch());
                }
                entry.origin = Some(orig);
            }
            let id = hex::encode_prefixed(entry.channel_id);
            if doc.channels.iter().any(|r| {
                r.channel_id == id
                    && (r.scope_key.as_deref().is_some_and(|s| s != scope)
                        || r.origin != self.origin)
            }) {
                return Err(origin_mismatch());
            }
            let next = merged(cur, &entry)?;
            let json = serde_json::to_string(&JsonEntry::from(&next)).map_err(inv_err)?;
            let desc = serde_json::to_string(&next.descriptor).map_err(inv_err)?;
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(io_err)?
                .as_secs();
            let now =
                i64::try_from(secs).map_err(|_| io_err("system time exceeds the store's range"))?;
            let chain_id = i64::try_from(next.chain_id)
                .map_err(|_| inv_err("chainId exceeds the store's range"))?;
            doc.channels
                .retain(|r| r.scope_key.as_deref() != Some(&scope) || r.channel_id == id);
            let idx = doc.channels.iter().position(|r| r.channel_id == id);
            let (echo, grace, created, acc, spent, spent_cum) = idx
                .map(|i| {
                    let r = &mut doc.channels[i];
                    (
                        std::mem::take(&mut r.challenge_echo),
                        r.grace_ready_at,
                        r.created_at,
                        std::mem::take(&mut r.accepted_cumulative),
                        std::mem::take(&mut r.server_spent),
                        r.server_spent_cumulative.take(),
                    )
                })
                .unwrap_or_else(|| ("{}".into(), 0, now, "0".into(), "0".into(), None));
            let row = Row {
                channel_id: id,
                version: 2,
                scope_key: Some(scope.clone()),
                origin: self.origin.clone(),
                request_url: self.request_url.clone(),
                chain_id,
                escrow_contract: format!("{:#x}", next.escrow),
                token: next.descriptor.token.clone(),
                payee: next.descriptor.payee.clone(),
                payer: next.descriptor.payer.clone(),
                authorized_signer: next.descriptor.authorized_signer.clone(),
                salt: next.descriptor.salt.clone(),
                deposit: next.deposit.to_string(),
                cumulative_amount: next.cumulative_amount.to_string(),
                challenge_echo: echo,
                state: ACTIVE.into(),
                close_requested_at: 0,
                grace_ready_at: grace,
                created_at: created,
                last_used_at: now,
                accepted_cumulative: acc,
                server_spent: spent,
                session_protocol: "v2".into(),
                descriptor_json: Some(desc),
                entry_json: Some(json),
                server_spent_cumulative: spent_cum,
            };
            match idx {
                Some(i) => doc.channels[i] = row,
                None => doc.channels.push(row),
            }
            Ok(true)
        })
    }

    fn delete(&self, key: &str) -> Result<(), StoreFault> {
        let scope = self.scoped_key(key);
        self.change(|doc| {
            doc.channels
                .retain(|r| r.scope_key.as_deref() != Some(&scope));
            Ok(())
        })
    }

    fn server_spent(&self, key: &str, id: &Hash) -> Result<Option<u128>, StoreFault> {
        let (scope, id) = (self.scoped_key(key), hex::encode_prefixed(id));
        Ok(self
            .read()?
            .channels
            .iter()
            .find(|r| r.scope_key.as_deref() == Some(&scope) && r.channel_id == id)
            .filter(|r| {
                r.server_spent_cumulative
                    .as_ref()
                    .is_none_or(|c| *c == r.cumulative_amount)
            })
            .and_then(|r| r.server_spent.parse::<u128>().ok())
            .filter(|&s| s > 0))
    }

    fn set_server_spent(&self, key: &str, id: &Hash, spent: u128) -> Result<bool, StoreFault> {
        let (scope, id) = (self.scoped_key(key), hex::encode_prefixed(id));
        self.change(|doc| {
            let Some(r) = doc
                .channels
                .iter_mut()
                .find(|r| r.scope_key.as_deref() == Some(&scope) && r.channel_id == id)
            else {
                return Ok(false);
            };
            let rec = r
                .server_spent
                .parse::<u128>()
                .map_err(|e| inv_err(format!("invalid server_spent: {e}")))?;
            if !spent_advances(Some(rec), spent) {
                return Ok(false);
            }
            r.server_spent = spent.to_string();
            r.server_spent_cumulative = Some(r.cumulative_amount.clone());
            Ok(true)
        })
    }
}

fn parse_doc(path: &Path, bytes: Option<&[u8]>) -> Result<Document, StoreFault> {
    let Some(bytes) = bytes else {
        return Ok(Document {
            version: DOCUMENT_VERSION,
            ..Document::default()
        });
    };
    let doc: Document =
        serde_json::from_slice(bytes).map_err(|e| inv_err(format!("{}: {e}", path.display())))?;
    if doc.version != DOCUMENT_VERSION {
        return Err(inv_err(format!(
            "{} has version {}, this nanocode reads version {DOCUMENT_VERSION}",
            path.display(),
            doc.version
        )));
    }
    Ok(doc)
}

fn import_row(row: &BTreeMap<String, sqlite::Value>) -> Result<Row, StoreFault> {
    let txt = |c| match row.get(c)? {
        sqlite::Value::Text(s) => Some(s.clone()),
        sqlite::Value::Integer(v) => Some(v.to_string()),
        sqlite::Value::Real(v) => Some(v.to_string()),
        sqlite::Value::Null | sqlite::Value::Blob(_) => None,
    };
    let int = |c| match row.get(c)? {
        sqlite::Value::Integer(v) => Some(*v),
        sqlite::Value::Text(s) => s.trim().parse().ok(),
        sqlite::Value::Null | sqlite::Value::Real(_) | sqlite::Value::Blob(_) => None,
    };
    let miss = |c| inv_err(format!("{DATABASE_FILE} row is missing {c}"));
    let rtxt = |c| txt(c).ok_or_else(|| miss(c));
    let rint = |c| int(c).ok_or_else(|| miss(c));
    let fb = |c, d: &str| txt(c).unwrap_or_else(|| d.to_owned());
    Ok(Row {
        channel_id: rtxt("channel_id")?,
        version: int("version").unwrap_or(1),
        scope_key: txt("scope_key"),
        origin: rtxt("origin")?,
        request_url: fb("request_url", ""),
        chain_id: rint("chain_id")?,
        escrow_contract: rtxt("escrow_contract")?,
        token: rtxt("token")?,
        payee: rtxt("payee")?,
        payer: rtxt("payer")?,
        authorized_signer: rtxt("authorized_signer")?,
        salt: rtxt("salt")?,
        deposit: rtxt("deposit")?,
        cumulative_amount: rtxt("cumulative_amount")?,
        challenge_echo: fb("challenge_echo", "{}"),
        state: fb("state", ACTIVE),
        close_requested_at: int("close_requested_at").unwrap_or(0),
        grace_ready_at: int("grace_ready_at").unwrap_or(0),
        created_at: rint("created_at")?,
        last_used_at: rint("last_used_at")?,
        accepted_cumulative: fb("accepted_cumulative", "0"),
        server_spent: fb("server_spent", "0"),
        session_protocol: fb("session_protocol", "v1"),
        descriptor_json: txt("descriptor_json"),
        entry_json: txt("entry_json"),
        server_spent_cumulative: txt("server_spent_cumulative"),
    })
}

fn import_db(db: &Path) -> Result<Vec<Row>, StoreFault> {
    let Some(records) = sqlite::read_table(db, "channels").map_err(|e| {
        io_err(format!(
            "reading the sessions in {}: {e}; move it aside to start without them",
            db.display()
        ))
    })?
    else {
        return Ok(Vec::new());
    };
    let mut rows = records
        .iter()
        .map(import_row)
        .collect::<Result<Vec<_>, _>>()?;
    let mut best: BTreeMap<(String, String, String, String, i64), usize> = BTreeMap::new();
    let rank = |r: &Row| {
        (
            r.scope_key.is_some(),
            r.state == ACTIVE,
            r.last_used_at,
            r.created_at,
            r.channel_id.clone(),
        )
    };
    for (i, r) in rows.iter().enumerate().filter(|(_, r)| {
        !r.origin.is_empty() && r.session_protocol == "v2" && r.descriptor_json.is_some()
    }) {
        let part = (
            r.origin.clone(),
            r.payee.to_lowercase(),
            r.token.to_lowercase(),
            r.escrow_contract.to_lowercase(),
            r.chain_id,
        );
        if best.get(&part).is_none_or(|&c| rank(&rows[c]) < rank(r)) {
            best.insert(part, i);
        }
    }
    for ((o, p, t, e, c), i) in best {
        if rows[i].scope_key.is_none() {
            let scope = format!("{o}\n{p}:{t}:{e}:{c}");
            if rows.iter().all(|r| r.scope_key.as_deref() != Some(&scope)) {
                rows[i].scope_key = Some(scope);
            }
        }
    }
    rows.retain(|r| r.scope_key.is_some());
    Ok(rows)
}

impl FileChannelStore {
    pub fn open(opts: FileChannelStoreOptions) -> Result<Self, StoreFault> {
        let db = match opts.path {
            Some(p) => p,
            None => default_channel_database_path().map_err(|e| match e {
                Fault::Io(m) => StoreFault::Io(m),
                other => io_err(other),
            })?,
        };
        if let Some(p) = db.parent() {
            fs::create_dir_all(p).map_err(io_err)?;
        }
        let doc = db.with_extension("json");
        let request_url = opts.request_url.unwrap_or_else(|| opts.namespace.clone());
        let origin = nanocode_http::Url::parse(&request_url)
            .map(|u| u.origin().ascii_serialization())
            .unwrap_or_else(|_| opts.namespace.clone());
        let store = FileStore {
            namespace: opts.namespace,
            origin,
            database: db,
            document: Revisioned::new(doc),
            request_url,
        };
        store.import()?;
        Ok(Self {
            inner: Arc::new(store),
        })
    }

    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(&FileStore) -> Result<T, StoreFault> + Send + 'static,
    ) -> Result<T, StoreFault> {
        let s = self.inner.clone();
        nanocode_platform::spawn_blocking(move || work(&s))
            .await
            .map_err(io_err)?
    }
}

#[derive(Clone)]
pub enum ChannelStore {
    Memory(Arc<MemoryChannelStore>),
    File(FileChannelStore),
}

impl Default for ChannelStore {
    fn default() -> Self {
        Self::Memory(Arc::default())
    }
}

impl From<FileChannelStore> for ChannelStore {
    fn from(s: FileChannelStore) -> Self {
        Self::File(s)
    }
}

impl ChannelStore {
    pub(crate) async fn get(&self, key: &str) -> Result<Option<StoredChannelEntry>, StoreFault> {
        match self {
            Self::Memory(s) => Ok(s.entries.read(|e| e.get(key).cloned())),
            Self::File(s) => {
                let k = key.to_owned();
                s.blocking(move |s| s.get(&k)).await
            }
        }
    }

    pub(crate) async fn set(&self, entry: &StoredChannelEntry) -> Result<(), StoreFault> {
        match self {
            Self::Memory(s) => s.write(entry, None).map(drop),
            Self::File(s) => {
                let e = entry.clone();
                s.blocking(move |s| s.write(&e, None).map(drop)).await
            }
        }
    }

    pub(crate) async fn reserve(
        &self,
        entry: &StoredChannelEntry,
        base: u128,
    ) -> Result<bool, StoreFault> {
        match self {
            Self::Memory(s) => s.write(entry, Some(base)),
            Self::File(s) => {
                let e = entry.clone();
                s.blocking(move |s| s.write(&e, Some(base))).await
            }
        }
    }

    pub(crate) async fn delete(&self, key: &str) -> Result<(), StoreFault> {
        match self {
            Self::Memory(s) => {
                s.entries.update(|e| e.remove(key).map(drop));
                s.server_spent.update(|e| e.remove(key).map(drop));
                Ok(())
            }
            Self::File(s) => {
                let k = key.to_owned();
                s.blocking(move |s| s.delete(&k)).await
            }
        }
    }

    pub(crate) async fn server_spent(
        &self,
        key: &str,
        id: &Hash,
    ) -> Result<Option<u128>, StoreFault> {
        match self {
            Self::Memory(s) => Ok(s.server_spent(key, id)),
            Self::File(s) => {
                let (k, id) = (key.to_owned(), *id);
                s.blocking(move |s| s.server_spent(&k, &id)).await
            }
        }
    }

    pub(crate) async fn set_server_spent(
        &self,
        key: &str,
        id: &Hash,
        spent: u128,
    ) -> Result<bool, StoreFault> {
        match self {
            Self::Memory(s) => Ok(s.set_server_spent(key, id, spent)),
            Self::File(s) => {
                let (k, id) = (key.to_owned(), *id);
                s.blocking(move |s| s.set_server_spent(&k, &id, spent))
                    .await
            }
        }
    }
}
