use nanocode_durability::{
    EncodedPayload, OwnedState, OwnerId, Settle, SharedStore, StateCommit, StateStore, StoreRecord,
    StoredState, SummaryUpdate,
};
use nanocode_sync::{Actor, Atom};
use nanocode_tool_host::code_mode::{
    CellJournal, CellJournalSink, CellJournalUpdate, JournaledCallState,
};
use nanocode_tool_host::embedded::HostFuture;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Display,
    sync::{Arc, LazyLock, Weak},
};

const VERSION: u32 = 2;

pub(crate) struct DurableCellJournals {
    store: SharedStore,
    sessions: Arc<Atom<HashMap<String, Actor<Session>>>>,
}

#[derive(Default)]
enum Session {
    #[default]
    Unread,
    Owned {
        owned: OwnedState,
        cells: BTreeMap<u64, Cell>,
        catalogs: HashSet<String>,
        stored: Option<String>,
    },
}

enum Cell {
    Numbered(BTreeSet<u64>),
    Chained(Vec<String>),
}

#[derive(serde::Deserialize)]
struct Head {
    version: u32,
    #[serde(default)]
    cells: BTreeMap<u64, String>,
    #[serde(default)]
    numbered: BTreeMap<u64, BTreeSet<u64>>,
    #[serde(default)]
    stored: Option<String>,
}

#[derive(serde::Deserialize)]
struct Versioned {
    version: Option<serde::de::IgnoredAny>,
}

#[derive(serde::Serialize)]
struct HeadRef<'a> {
    version: u32,
    cells: BTreeMap<u64, &'a str>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    numbered: BTreeMap<u64, &'a BTreeSet<u64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stored: Option<&'a str>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Link {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    catalog: Option<String>,
    update: CellJournalUpdate,
}

fn err_str(error: impl Display) -> String {
    error.to_string()
}

fn state_id(session_id: &str) -> String {
    format!("{session_id}:cells")
}

fn cell_key(cell_id: u64, seq: u64) -> String {
    format!("{cell_id}/{seq}")
}

fn keeps_head() -> bool {
    crate::sim::mutated(crate::sim::Mutation::CellJournalKeepsHead)
}

impl DurableCellJournals {
    pub(crate) fn new(store: SharedStore) -> Arc<Self> {
        Arc::new(Self {
            store,
            sessions: Arc::default(),
        })
    }

    fn catalog(tools: &Arc<[Value]>) -> Result<EncodedPayload, String> {
        type Catalogs = Vec<(Weak<[Value]>, EncodedPayload)>;
        static CATALOGS: LazyLock<Atom<Catalogs>> = LazyLock::new(Atom::default);
        if let Some(catalog) = CATALOGS.read(|list| {
            list.iter()
                .find(|(held, _)| std::ptr::eq(held.as_ptr(), Arc::as_ptr(tools)))
                .map(|(_, c)| c.clone())
        }) {
            return Ok(catalog);
        }
        let catalog = EncodedPayload::encode(&**tools).map_err(err_str)?;
        CATALOGS.update(|list| {
            list.retain(|(held, _)| held.strong_count() > 0);
            list.push((Arc::downgrade(tools), catalog.clone()));
        });
        Ok(catalog)
    }

    fn on_session<T, F>(&self, session_id: String, f: F) -> HostFuture<'static, Result<T, String>>
    where
        T: Send + 'static,
        F: FnOnce(SharedStore, String, &mut Session) -> HostFuture<'_, Result<T, String>>
            + Send
            + 'static,
    {
        let (store, sessions) = (self.store.clone(), Arc::clone(&self.sessions));
        Box::pin(async move {
            let actor = get_session(&sessions, &session_id)?;
            actor
                .run(move |slot| f(store, session_id, slot))
                .await
                .map_err(err_str)?
        })
    }
}

fn get_session(
    sessions: &Atom<HashMap<String, Actor<Session>>>,
    session_id: &str,
) -> Result<Actor<Session>, String> {
    let running = |map: &HashMap<String, Actor<Session>>| {
        map.get(session_id).filter(|s| !s.is_stopped()).cloned()
    };
    if let Some(s) = sessions.read(running) {
        return Ok(s);
    }
    let spawned = Actor::spawn(Session::Unread).map_err(err_str)?;
    Ok(sessions.update(|map| {
        running(map).unwrap_or_else(|| {
            map.insert(session_id.to_owned(), spawned.clone());
            spawned.clone()
        })
    }))
}

async fn chain(store: &SharedStore, state: &str, tip: String) -> Result<Vec<String>, String> {
    let mut keys = vec![tip];
    while let Some(key) = keys.last() {
        let link: Link = EncodedPayload::by_key(key)
            .load(&mut store.clone(), state)
            .await
            .and_then(|p| p.decode())
            .map_err(err_str)?;
        match link.previous {
            Some(previous) => keys.push(previous),
            None => break,
        }
    }
    keys.reverse();
    Ok(keys)
}

async fn owned<'a>(
    store: &SharedStore,
    session_id: &str,
    session: &'a mut Session,
) -> Result<
    (
        &'a mut OwnedState,
        &'a mut BTreeMap<u64, Cell>,
        &'a mut HashSet<String>,
        &'a mut Option<String>,
    ),
    String,
> {
    if matches!(session, Session::Unread) {
        let state = state_id(session_id);
        let owned = store
            .clone()
            .acquire(&state, OwnerId::new())
            .await
            .map_err(err_str)?;
        let head = match owned.state.payload.as_deref() {
            None => Head {
                version: VERSION,
                cells: BTreeMap::new(),
                numbered: BTreeMap::new(),
                stored: None,
            },
            Some(payload) => {
                if serde_json::from_str::<Versioned>(payload)
                    .map_err(err_str)?
                    .version
                    .is_some()
                {
                    serde_json::from_str(payload).map_err(err_str)?
                } else {
                    Head {
                        version: VERSION,
                        cells: BTreeMap::new(),
                        numbered: serde_json::from_str(payload).map_err(err_str)?,
                        stored: None,
                    }
                }
            }
        };
        if head.version != VERSION {
            return Err(format!(
                "cell journals of session {session_id} have format {}, and this release reads {VERSION}",
                head.version
            ));
        }
        let mut cells: BTreeMap<_, _> = head
            .numbered
            .into_iter()
            .map(|(c, seqs)| (c, Cell::Numbered(seqs)))
            .collect();
        for (cell, tip) in head.cells {
            cells.insert(cell, Cell::Chained(chain(store, &state, tip).await?));
        }
        *session = Session::Owned {
            owned,
            cells,
            catalogs: HashSet::new(),
            stored: head.stored,
        };
    }
    match session {
        Session::Owned {
            owned,
            cells,
            catalogs,
            stored,
        } => Ok((owned, cells, catalogs, stored)),
        Session::Unread => Err("cell journals were not read".to_owned()),
    }
}

async fn write_slot<F>(slot: &mut Session, keep_on_err: bool, f: F) -> Result<(), String>
where
    F: for<'a> FnOnce(&'a mut Session) -> HostFuture<'a, Result<(), String>>,
{
    let mut session = std::mem::replace(slot, Session::Unread);
    let res = f(&mut session).await;
    if res.is_ok() || keep_on_err {
        *slot = session;
    }
    res
}

async fn replace(
    store: &SharedStore,
    session_id: &str,
    owned: &mut OwnedState,
    cells: &BTreeMap<u64, Cell>,
    stored: Option<&str>,
    records: &[StoreRecord],
    settle: Settle,
) -> Result<(), String> {
    let mut head = HeadRef {
        version: VERSION,
        cells: BTreeMap::new(),
        numbered: BTreeMap::new(),
        stored,
    };
    for (cell, journal) in cells {
        match journal {
            Cell::Numbered(seqs) => {
                head.numbered.insert(*cell, seqs);
            }
            Cell::Chained(keys) => {
                if let Some(tip) = keys.last() {
                    head.cells.insert(*cell, tip);
                }
            }
        }
    }
    let payload = serde_json::to_string(&head).map_err(err_str)?;
    let committed = store
        .clone()
        .commit(
            &state_id(session_id),
            &owned.owner,
            owned.state.revision,
            StateCommit {
                payload: &payload,
                records,
                events: &[],
                summary: &SummaryUpdate::Unchanged,
                settle,
            },
        )
        .await
        .map_err(err_str)?;
    owned.state = StoredState {
        revision: committed.revision,
        payload: Some(payload),
    };
    Ok(())
}

fn blanked(cell_id: u64, cell: Cell) -> Vec<StoreRecord> {
    let keys = match cell {
        Cell::Numbered(seqs) => seqs.into_iter().map(|seq| cell_key(cell_id, seq)).collect(),
        Cell::Chained(keys) => keys,
    };
    keys.into_iter()
        .map(|key| StoreRecord {
            key,
            value: Default::default(),
        })
        .collect()
}

fn settlement(update: &CellJournalUpdate) -> Settle {
    let dropped =
        update.is_dropped() && !crate::sim::mutated(crate::sim::Mutation::DroppedMarkerOrdered);
    let completed = update
        .calls
        .iter()
        .all(|c| matches!(c.state, JournaledCallState::Completed { .. }));
    if dropped || !completed {
        Settle::Durable
    } else {
        Settle::Ordered
    }
}

async fn append(
    store: &SharedStore,
    session: &mut Session,
    update: CellJournalUpdate,
    catalog: Option<Result<EncodedPayload, String>>,
    settle: Settle,
) -> Result<(), String> {
    let (owned, cells, catalogs, stored) = owned(store, &update.session_id, session).await?;
    let mut records = Vec::new();
    let (mut keys, catalog) = match catalog {
        Some(catalog) => {
            if let Some(replaced) = cells.remove(&update.cell_id) {
                records.extend(blanked(update.cell_id, replaced));
            }
            let mut catalog = catalog?;
            if catalogs.insert(catalog.key().to_owned()) {
                let mut pooled = Vec::new();
                catalog.stage(&mut pooled);
                store
                    .pool(&state_id(&update.session_id), pooled)
                    .await
                    .map_err(err_str)?;
            }
            (Vec::new(), Some(catalog.key().to_owned()))
        }
        None => match cells.remove(&update.cell_id) {
            Some(Cell::Chained(keys)) => (keys, None),
            Some(Cell::Numbered(_)) | None => {
                return Err(format!(
                    "cell {} has no journal to continue",
                    update.cell_id
                ));
            }
        },
    };
    let (session_id, cell_id) = (update.session_id.clone(), update.cell_id);
    let mut link = EncodedPayload::encode(&Link {
        previous: keys.last().cloned(),
        catalog,
        update,
    })
    .map_err(err_str)?;
    keys.push(link.key().to_owned());
    link.stage(&mut records);
    cells.insert(cell_id, Cell::Chained(keys));
    replace(
        store,
        &session_id,
        owned,
        cells,
        stored.as_deref(),
        &records,
        settle,
    )
    .await
}

impl CellJournalSink for DurableCellJournals {
    fn save(&self, mut update: CellJournalUpdate) -> HostFuture<'static, Result<(), String>> {
        let settle = settlement(&update);
        let catalog = update
            .header
            .as_mut()
            .map(|h| Self::catalog(&std::mem::take(&mut h.tools)));
        self.on_session(update.session_id.clone(), move |store, _, slot| {
            Box::pin(write_slot(slot, keeps_head(), move |s| {
                Box::pin(async move { append(&store, s, update, catalog, settle).await })
            }))
        })
    }

    fn forget(&self, session_id: &str, cell_id: u64) -> HostFuture<'static, ()> {
        let fut = self.on_session(session_id.to_owned(), move |store, sid, slot| {
            Box::pin(write_slot(slot, keeps_head(), move |s| {
                Box::pin(async move {
                    let (owned, cells, _, stored) = owned(&store, &sid, s).await?;
                    let Some(cell) = cells.remove(&cell_id) else {
                        return Ok(());
                    };
                    let records = blanked(cell_id, cell);
                    replace(
                        &store,
                        &sid,
                        owned,
                        cells,
                        stored.as_deref(),
                        &records,
                        Settle::Ordered,
                    )
                    .await
                })
            }))
        });
        Box::pin(async move {
            if let Err(error) = fut.await {
                nanocode_trace::warn!(cell_id, %error, "a Code Mode cell journal could not be forgotten");
            }
        })
    }

    fn load(&self, session_id: &str) -> HostFuture<'static, Result<Vec<CellJournal>, String>> {
        let loading = self.load_for_recovery(session_id);
        Box::pin(async move { loading.await.map(|(cells, _)| cells) })
    }

    fn load_for_recovery(
        &self,
        session_id: &str,
    ) -> HostFuture<'static, Result<(Vec<CellJournal>, bool), String>> {
        self.on_session(session_id.to_owned(), |store, sid, slot| {
            Box::pin(load(store, sid, slot))
        })
    }

    fn save_stored(
        &self,
        session_id: &str,
        stored: String,
    ) -> HostFuture<'static, Result<(), String>> {
        self.on_session(session_id.to_owned(), move |store, sid, slot| {
            Box::pin(write_slot(slot, false, move |s| {
                Box::pin(async move { save_stored(&store, &sid, stored, s).await })
            }))
        })
    }

    fn load_stored(&self, session_id: &str) -> HostFuture<'static, Result<Option<String>, String>> {
        self.on_session(session_id.to_owned(), |store, sid, slot| {
            Box::pin(load_stored(store, sid, slot))
        })
    }
}

async fn load(
    store: SharedStore,
    session_id: String,
    session: &mut Session,
) -> Result<(Vec<CellJournal>, bool), String> {
    let (owned, cells, _, _) = owned(&store, &session_id, session).await?;
    let pristine = owned.state.payload.is_none();
    let state = state_id(&session_id);
    let mut journals = Vec::new();
    for (cell_id, cell) in cells.iter() {
        let mut updates = Vec::new();
        match cell {
            Cell::Numbered(seqs) => {
                let keys: Vec<_> = seqs.iter().map(|seq| cell_key(*cell_id, *seq)).collect();
                let values = store
                    .clone()
                    .read_records(&state, &keys)
                    .await
                    .map_err(err_str)?;
                for value in values.into_iter().flatten().filter(|v| !v.is_empty()) {
                    updates
                        .push(serde_json::from_str::<CellJournalUpdate>(&value).map_err(err_str)?);
                }
            }
            Cell::Chained(keys) => {
                let links: Vec<_> = keys.iter().map(|k| EncodedPayload::by_key(k)).collect();
                for payload in EncodedPayload::load_many(&links, &mut store.clone(), &state)
                    .await
                    .map_err(err_str)?
                {
                    let mut link: Link = payload.decode().map_err(err_str)?;
                    if let (Some(header), Some(catalog)) = (&mut link.update.header, &link.catalog)
                    {
                        header.tools = EncodedPayload::by_key(catalog)
                            .load(&mut store.clone(), &state)
                            .await
                            .and_then(|p| p.decode())
                            .map_err(err_str)?;
                    }
                    updates.push(link.update);
                }
            }
        }
        journals.extend(CellJournal::fold(updates));
    }
    Ok((journals, pristine))
}

async fn save_stored(
    store: &SharedStore,
    session_id: &str,
    stored: String,
    session: &mut Session,
) -> Result<(), String> {
    let (owned, cells, _, saved) = owned(store, session_id, session).await?;
    let mut payload = EncodedPayload::from_json(stored.into());
    if saved.as_deref() == Some(payload.key()) {
        return Ok(());
    }
    let mut records = saved
        .clone()
        .map(|key| StoreRecord {
            key,
            value: Default::default(),
        })
        .into_iter()
        .collect::<Vec<_>>();
    let key = payload.key().to_owned();
    payload.stage(&mut records);
    replace(
        store,
        session_id,
        owned,
        cells,
        Some(&key),
        &records,
        Settle::Ordered,
    )
    .await?;
    *saved = Some(key);
    Ok(())
}

async fn load_stored(
    store: SharedStore,
    session_id: String,
    session: &mut Session,
) -> Result<Option<String>, String> {
    let (_, _, _, saved) = owned(&store, &session_id, session).await?;
    let Some(key) = saved.clone() else {
        return Ok(None);
    };
    EncodedPayload::by_key(&key)
        .load(&mut store.clone(), &state_id(&session_id))
        .await
        .and_then(|p| p.json().map(str::to_owned))
        .map(Some)
        .map_err(err_str)
}
