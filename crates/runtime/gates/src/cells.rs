pub const CELL_TOOLS: [&str; 2] = ["exec", "wait"];

#[must_use]
pub fn replayed(tool: &str) -> bool {
    CELL_TOOLS.contains(&tool) && !crate::sim::mutated(crate::sim::Mutation::CellsRedispatched)
}

#[cfg(not(nanocode_gates_only))]
mod pages;

#[cfg(not(nanocode_gates_only))]
mod inner {
    use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
    use std::sync::Arc;

    use nanocode_gatelog::formats::{CELLS_SLOT_VERSION, CELLS_VERSION};
    use nanocode_gatelog::{GateStore, Hash, STORED_CELLS_SESSION_PREFIX, Session};
    use nanocode_sync::{Actor, Atom, Slot};
    use nanocode_tool_host::code_mode::{
        CellJournal, CellJournalHeader, CellJournalSink, CellJournalUpdate,
    };
    use nanocode_tool_host::embedded::HostFuture;
    use serde::{Deserialize, Serialize};
    use serde_json::value::RawValue;

    use super::pages;

    pub(super) type Slots = BTreeMap<String, u32>;
    type Gates = Arc<dyn GateStore + Send + Sync>;

    const SCRIPT: &str = "\0script";
    const TOOLS: &str = "\0tools";

    #[derive(Clone, Default, Serialize, Deserialize)]
    pub(super) struct Refs {
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        stored: Slots,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        script: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tools: Option<u32>,
    }

    impl Refs {
        fn named(&self) -> impl Iterator<Item = (&str, u32)> {
            self.stored
                .iter()
                .map(|(name, slot)| (name.as_str(), *slot))
                .chain(self.script.map(|slot| (SCRIPT, slot)))
                .chain(self.tools.map(|slot| (TOOLS, slot)))
        }
    }

    #[derive(Clone, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum Placed {
        Slots(Slots),
        Text(String),
    }

    #[derive(Default)]
    pub struct Cells {
        cells: BTreeMap<u64, Vec<CellJournalUpdate>>,
        stored: Option<String>,
        current: Option<Placed>,
        pub(super) refs: BTreeMap<u64, Refs>,
        known: BTreeMap<String, BTreeMap<u32, Hash>>,
        held: BTreeMap<String, BTreeSet<u32>>,
        pending: Vec<(String, u32, String)>,
        unverified: BTreeSet<(String, u32)>,
        forgotten: BTreeMap<u64, Refs>,
        fresh: bool,
        pristine: bool,
        pub(super) pages: pages::Pages,
    }

    #[must_use]
    pub fn stored_session(session_id: &str) -> Session {
        Session::new([STORED_CELLS_SESSION_PREFIX, session_id].concat())
    }

    fn slot_session(session_id: &str, name: &str, slot: u32) -> Session {
        use std::fmt::Write as _;
        let digest = nanocode_gatelog::hash(name.as_bytes());
        let mut id = String::with_capacity(session_id.len() + 52);
        let _ = write!(id, "{STORED_CELLS_SESSION_PREFIX}{session_id}\0{slot}\0");
        for byte in &digest[..16] {
            let _ = write!(id, "{byte:02x}");
        }
        Session::new(id)
    }

    fn versioned(json: &[u8]) -> Vec<u8> {
        let mut body = Vec::with_capacity(1 + json.len());
        body.push(CELLS_SLOT_VERSION);
        body.extend_from_slice(json);
        body
    }

    fn unversioned(body: &[u8], what: &str) -> Result<Vec<u8>, String> {
        match body.split_first() {
            Some((&CELLS_SLOT_VERSION, rest)) => Ok(rest.to_vec()),
            Some((version, _)) => Err(format!(
                "{what} is version {version}, not {CELLS_SLOT_VERSION}"
            )),
            None => Err(format!("{what} is empty")),
        }
    }

    fn header_mut(
        cells: &mut BTreeMap<u64, Vec<CellJournalUpdate>>,
        id: u64,
    ) -> Option<&mut CellJournalHeader> {
        cells
            .get_mut(&id)
            .and_then(|updates| updates.first_mut())
            .and_then(|update| update.header.as_mut())
    }

    impl Cells {
        #[must_use]
        pub fn is_empty(&self) -> bool {
            self.cells.is_empty() && self.refs.is_empty() && self.stored.is_none()
        }

        pub fn encode(&mut self) -> Result<Vec<u8>, String> {
            self.pages.encode(&self.refs, &self.cells)
        }

        fn placed_slots(&self) -> impl Iterator<Item = (&str, u32)> {
            let current = match &self.current {
                Some(Placed::Slots(slots)) => Some(slots.iter().map(|(k, &v)| (k.as_str(), v))),
                _ => None,
            };
            current
                .into_iter()
                .flatten()
                .chain(self.refs.values().flat_map(Refs::named))
        }

        fn stage(
            &mut self,
            session: &Session,
            writes: &mut Vec<(Session, Vec<u8>)>,
        ) -> Result<Vec<u8>, String> {
            let unplaced: Vec<u64> = self
                .cells
                .iter()
                .filter(|(id, updates)| {
                    !self.refs.contains_key(id)
                        && updates.first().is_some_and(|u| u.header.is_some())
                })
                .map(|(&id, _)| id)
                .collect();
            for id in unplaced {
                let Some(header) = header_mut(&mut self.cells, id) else {
                    continue;
                };
                let script =
                    serde_json::to_string(&header.script).map_err(|error| error.to_string())?;
                let tools =
                    serde_json::to_string(&header.tools).map_err(|error| error.to_string())?;
                let values: Vec<(String, String)> = header
                    .stored
                    .iter()
                    .map(|(name, value)| {
                        serde_json::to_string(value)
                            .map(|text| (name.clone(), text))
                            .map_err(|error| error.to_string())
                    })
                    .collect::<Result<_, _>>()?;
                let mut refs = Refs {
                    script: Some(self.place(SCRIPT, script)),
                    tools: Some(self.place(TOOLS, tools)),
                    ..Refs::default()
                };
                for (name, text) in values {
                    let slot = self.place(&name, text);
                    refs.stored.insert(name, slot);
                }
                self.refs.insert(id, refs);
            }
            let mut taken = Vec::with_capacity(self.refs.len());
            for &id in self.refs.keys() {
                if let Some(header) = header_mut(&mut self.cells, id) {
                    taken.push((
                        id,
                        std::mem::take(&mut header.stored),
                        std::mem::take(&mut header.script),
                        std::mem::replace(&mut header.tools, Arc::from([])),
                    ));
                }
            }
            let encoded = self
                .pages
                .stage(session, &self.cells, writes)
                .and_then(|()| self.encode());
            for (id, stored, script, tools) in taken {
                if let Some(header) = header_mut(&mut self.cells, id) {
                    header.stored = stored;
                    header.script = script;
                    header.tools = tools;
                }
            }
            encoded
        }

        fn encode_stored(&mut self) -> Result<Option<Vec<u8>>, String> {
            let Some(stored) = self.stored.clone() else {
                return Ok(None);
            };
            let placed = match serde_json::from_str::<BTreeMap<String, serde_json::Value>>(&stored)
            {
                Ok(values) => {
                    let mut slots = Slots::new();
                    for (name, value) in values {
                        let text =
                            serde_json::to_string(&value).map_err(|error| error.to_string())?;
                        let slot = self.place(&name, text);
                        slots.insert(name, slot);
                    }
                    Placed::Slots(slots)
                }
                Err(_) => Placed::Text(stored),
            };
            let json = serde_json::to_vec(&placed).map_err(|error| error.to_string())?;
            self.current = Some(placed);
            Ok(Some(versioned(&json)))
        }

        fn place(&mut self, name: &str, text: String) -> u32 {
            let digest = nanocode_gatelog::hash(text.as_bytes());
            if let Some(slot) = self.known.get(name).and_then(|slots| {
                slots
                    .iter()
                    .find(|&(_, &known)| known == digest)
                    .map(|(&slot, _)| slot)
            }) {
                return slot;
            }
            let mut busy: BTreeSet<u32> = self.held.get(name).cloned().unwrap_or_default();
            busy.extend(
                self.placed_slots()
                    .filter(|(named, _)| *named == name)
                    .map(|(_, slot)| slot),
            );
            busy.extend(
                self.pending
                    .iter()
                    .filter(|(pending, _, _)| pending == name)
                    .map(|(_, slot, _)| *slot),
            );
            let slot = (0..).find(|slot| !busy.contains(slot)).unwrap_or(u32::MAX);
            if self
                .known
                .entry(name.to_owned())
                .or_default()
                .insert(slot, digest)
                .is_none()
                && !self.fresh
            {
                self.unverified.insert((name.to_owned(), slot));
            }
            self.pending.push((name.to_owned(), slot, text));
            slot
        }

        fn hold(&mut self) {
            let mut held: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
            for (name, slot) in self
                .placed_slots()
                .chain(self.forgotten.values().flat_map(Refs::named))
            {
                held.entry(name.to_owned()).or_default().insert(slot);
            }
            self.held = held;
        }

        pub fn decode(body: &[u8]) -> Result<Self, String> {
            match body.split_first() {
                Some((&CELLS_VERSION, json)) => pages::decode(json),
                Some((version, _)) => Err(format!(
                    "Code Mode cell journals are version {version}, expected {CELLS_VERSION}"
                )),
                None => Err("a Code Mode cell journal body is empty".to_owned()),
            }
        }

        async fn fill<S: GateStore + ?Sized>(
            &mut self,
            store: &S,
            session_id: &str,
            body: Option<Vec<u8>>,
        ) -> Result<(), String> {
            self.current = body
                .map(|body| {
                    serde_json::from_slice(&unversioned(&body, "a stored Code Mode values row")?)
                        .map_err(|error| error.to_string())
                })
                .transpose()?;
            let named: BTreeSet<(String, u32)> = self
                .placed_slots()
                .map(|(name, slot)| (name.to_owned(), slot))
                .collect();
            let sessions: Vec<Session> = named
                .iter()
                .map(|(name, slot)| slot_session(session_id, name, *slot))
                .collect();
            let bodies = self
                .pages
                .load(store, session_id, sessions, &mut self.cells)
                .await?;
            let mut values: BTreeMap<(String, u32), Arc<RawValue>> = BTreeMap::new();
            for ((name, slot), body) in named.into_iter().zip(bodies) {
                let Some(body) = body else {
                    return Err(format!(
                        "Code Mode cell journals name stored value {name:?} in slot {slot}, which holds no row"
                    ));
                };
                let text = unversioned(&body, "a stored Code Mode value slot")?;
                self.known
                    .entry(name.clone())
                    .or_default()
                    .insert(slot, nanocode_gatelog::hash(&text));
                let text = String::from_utf8(text).map_err(|error| error.to_string())?;
                values.insert(
                    (name, slot),
                    Arc::from(RawValue::from_string(text).map_err(|error| error.to_string())?),
                );
            }
            let gather = |slots: &Slots| -> BTreeMap<String, Arc<RawValue>> {
                slots
                    .iter()
                    .filter_map(|(name, &slot)| {
                        values
                            .get(&(name.clone(), slot))
                            .map(|value| (name.clone(), Arc::clone(value)))
                    })
                    .collect()
            };
            let part = |name: &str, slot: Option<u32>| -> Result<Option<Arc<RawValue>>, String> {
                slot.map(|slot| {
                    values
                        .get(&(name.to_owned(), slot))
                        .cloned()
                        .ok_or_else(|| {
                            format!(
                                "a Code Mode cell header names {name:?} slot {slot}, which was not read"
                            )
                        })
                })
                .transpose()
            };
            let ids: Vec<u64> = self.refs.keys().copied().collect();
            for id in ids {
                let refs = &self.refs[&id];
                let stored = gather(&refs.stored);
                let script = part(SCRIPT, refs.script)?;
                let tools = part(TOOLS, refs.tools)?;
                if let Some(header) = header_mut(&mut self.cells, id) {
                    header.stored = stored;
                    if let Some(script) = script {
                        header.script = serde_json::from_str(script.get())
                            .map_err(|error| error.to_string())?;
                    }
                    if let Some(tools) = tools {
                        header.tools =
                            serde_json::from_str(tools.get()).map_err(|error| error.to_string())?;
                    }
                }
            }
            self.stored = match &self.current {
                None => None,
                Some(Placed::Text(text)) => Some(text.clone()),
                Some(Placed::Slots(slots)) => {
                    Some(serde_json::to_string(&gather(slots)).map_err(|error| error.to_string())?)
                }
            };
            self.hold();
            Ok(())
        }

        pub async fn put<S: GateStore + ?Sized>(
            &mut self,
            store: &S,
            session: &Session,
        ) -> Result<(), String> {
            persist(
                store,
                session,
                &stored_session(session.id()),
                self,
                Write::Both,
            )
            .await
        }

        pub(crate) fn calls(&self) -> HashSet<String> {
            self.pages.calls()
        }

        fn journals(&self) -> Vec<CellJournal> {
            self.cells
                .values()
                .filter_map(|updates| CellJournal::fold(updates.iter().cloned()))
                .collect()
        }

        fn save(&mut self, update: CellJournalUpdate) -> Result<(), String> {
            if update.header.is_some() {
                let id = update.cell_id;
                self.pages.retire(id);
                self.cells.insert(id, vec![update]);
                self.refs.remove(&id);
                return Ok(());
            }
            let Some(updates) = self.cells.get_mut(&update.cell_id) else {
                return Err(format!(
                    "cell {} has no journal to continue",
                    update.cell_id
                ));
            };
            updates.push(update);
            Ok(())
        }

        fn forget(&mut self, cell_id: u64) -> Write {
            self.pages.retire(cell_id);
            let refs = self.refs.remove(&cell_id);
            let Some(updates) = self.cells.remove(&cell_id) else {
                return Write::None;
            };
            if !updates.iter().any(|update| update.finished) {
                return Write::Journals;
            }
            if let Some(refs) = refs {
                self.forgotten.insert(cell_id, refs);
            }
            Write::None
        }
    }

    enum Write {
        None,
        Journals,
        Stored,
        Both,
    }

    #[derive(Default)]
    enum Held {
        #[default]
        Unread,
        Lost(BTreeSet<u64>),
        Read(Cells),
    }

    enum Sessions {
        Async(Atom<HashMap<String, Actor<Held>>>),
        Sync(Atom<HashMap<String, Arc<Slot<Held>>>>),
    }

    pub struct GateCells {
        store: Gates,
        sessions: Sessions,
    }

    impl GateCells {
        #[must_use]
        pub fn new(store: Gates) -> Arc<Self> {
            Arc::new(Self {
                store,
                sessions: Sessions::Async(Atom::default()),
            })
        }

        #[must_use]
        pub fn new_sync(store: Gates) -> Arc<Self> {
            Arc::new(Self {
                store,
                sessions: Sessions::Sync(Atom::default()),
            })
        }

        pub(crate) fn evict(&self, session_id: &str) {
            match &self.sessions {
                Sessions::Async(map) => map.update(|m| {
                    m.remove(session_id);
                }),
                Sessions::Sync(map) => map.update(|m| {
                    m.remove(session_id);
                }),
            }
        }

        fn with<R: Send + 'static>(
            &self,
            session_id: &str,
            change: impl FnOnce(&mut Cells) -> Result<(R, Write), String> + Send + 'static,
        ) -> HostFuture<'static, Result<R, String>> {
            let store = Arc::clone(&self.store);
            let id = Session::new(session_id);
            match &self.sessions {
                Sessions::Async(map) => {
                    let running = |m: &HashMap<String, Actor<Held>>| {
                        m.get(session_id).filter(|a| !a.is_stopped()).cloned()
                    };
                    let session = match map.read(running) {
                        Some(actor) => Ok(actor),
                        None => Actor::spawn(Held::Unread)
                            .map_err(|error| error.to_string())
                            .map(|spawned| {
                                map.update(|m| {
                                    running(m).unwrap_or_else(|| {
                                        m.insert(session_id.to_owned(), spawned.clone());
                                        spawned.clone()
                                    })
                                })
                            }),
                    };
                    Box::pin(async move {
                        let ran = session?
                            .run(move |held| Box::pin(apply_change(store, id, held, change)));
                        ran.await.map_err(|stopped| stopped.to_string())?
                    })
                }
                Sessions::Sync(map) => {
                    let slot = map.read(|m| m.get(session_id).cloned()).unwrap_or_else(|| {
                        let created = Arc::new(Slot::new(Some(Held::Unread)));
                        map.update(|m| {
                            m.get(session_id).cloned().unwrap_or_else(|| {
                                m.insert(session_id.to_owned(), Arc::clone(&created));
                                Arc::clone(&created)
                            })
                        })
                    });
                    Box::pin(async move {
                        let mut held = slot.take().unwrap_or(Held::Unread);
                        let answer = apply_change(store, id, &mut held, change).await;
                        slot.put(held);
                        answer
                    })
                }
            }
        }
    }

    async fn apply_change<R>(
        store: Gates,
        id: Session,
        held: &mut Held,
        change: impl FnOnce(&mut Cells) -> Result<(R, Write), String>,
    ) -> Result<R, String> {
        let stored_id = stored_session(id.id());
        if !matches!(held, Held::Read(_)) {
            let mut cells = read(&*store, &id, &stored_id).await?;
            if let Held::Lost(forgotten) = held {
                for cell_id in std::mem::take(forgotten) {
                    cells.forget(cell_id);
                }
            }
            *held = Held::Read(cells);
        }
        let Held::Read(cells) = held else {
            return Err("Code Mode cell journals were not read".to_owned());
        };
        let (answer, write) = change(cells)?;
        if let Err(error) = persist(&*store, &id, &stored_id, cells, write).await {
            let forgotten = std::mem::take(&mut cells.forgotten).into_keys().collect();
            *held = Held::Lost(forgotten);
            return Err(error);
        }
        Ok(answer)
    }

    async fn read<S: GateStore + ?Sized>(
        store: &S,
        id: &Session,
        stored_id: &Session,
    ) -> Result<Cells, String> {
        let mut rows = cells_many(store, &[id.clone(), stored_id.clone()])
            .await?
            .into_iter();
        let (read, stored) = (rows.next().flatten(), rows.next().flatten());
        let mut cells = match read {
            Some(body) => Cells::decode(&body)?,
            None => Cells {
                fresh: stored.is_none(),
                pristine: stored.is_none(),
                ..Cells::default()
            },
        };
        cells.fill(store, id.id(), stored).await?;
        Ok(cells)
    }

    pub(super) async fn cells_many<S: GateStore + ?Sized>(
        store: &S,
        sessions: &[Session],
    ) -> Result<Vec<Option<Vec<u8>>>, String> {
        if crate::sim::mutated(crate::sim::Mutation::CellSlotsReadEach) {
            let mut bodies = Vec::with_capacity(sessions.len());
            for session in sessions {
                bodies.push(store.cells(session).await.map_err(|e| e.to_string())?);
            }
            return Ok(bodies);
        }
        store
            .cells_many(sessions)
            .await
            .map_err(|error| error.to_string())
    }

    async fn persist<S: GateStore + ?Sized>(
        store: &S,
        id: &Session,
        stored_id: &Session,
        cells: &mut Cells,
        write: Write,
    ) -> Result<(), String> {
        if matches!(write, Write::None) {
            return Ok(());
        }
        let stored = if matches!(write, Write::Stored | Write::Both) {
            cells.encode_stored()?
        } else {
            None
        };
        let mut pages = Vec::new();
        let journals = if matches!(write, Write::Journals | Write::Both) {
            Some(cells.stage(id, &mut pages)?)
        } else {
            None
        };
        let pending: Vec<(Session, Vec<u8>, bool)> = std::mem::take(&mut cells.pending)
            .into_iter()
            .map(|(name, slot, text)| {
                let unverified = cells.unverified.remove(&(name.clone(), slot));
                (
                    slot_session(id.id(), &name, slot),
                    versioned(text.as_bytes()),
                    unverified,
                )
            })
            .collect();
        let checked: Vec<Session> = pending
            .iter()
            .filter(|(_, _, u)| *u)
            .map(|(s, _, _)| s.clone())
            .collect();
        let mut found = if checked.is_empty() {
            Vec::new()
        } else {
            cells_many(store, &checked).await?
        }
        .into_iter();
        let mut owned: Vec<(Session, Vec<u8>)> = Vec::with_capacity(pending.len() + 2);
        for (session, body, unverified) in pending {
            if unverified && found.next().flatten().is_some_and(|s| s == body) {
                continue;
            }
            owned.push((session, body));
        }
        if let Some(body) = stored {
            owned.push((stored_id.clone(), body));
        }
        owned.extend(pages);
        let wrote_journals = journals.is_some();
        if let Some(body) = journals {
            owned.push((id.clone(), body));
        }
        match owned.as_slice() {
            [] => {}
            [(session, body)] => store
                .put_cells(session, body)
                .await
                .map_err(|error| error.to_string())?,
            many => {
                let batch: Vec<(&Session, &[u8])> =
                    many.iter().map(|(s, b)| (s, b.as_slice())).collect();
                store
                    .put_cells_many(&batch)
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
        if wrote_journals {
            cells.pristine = false;
            cells.forgotten.clear();
        }
        cells.hold();
        Ok(())
    }

    impl CellJournalSink for GateCells {
        fn load_for_recovery(
            &self,
            session_id: &str,
        ) -> HostFuture<'static, Result<(Vec<CellJournal>, bool), String>> {
            self.with(session_id, |cells| {
                Ok(((cells.journals(), cells.pristine), Write::None))
            })
        }

        fn save(&self, update: CellJournalUpdate) -> HostFuture<'static, Result<(), String>> {
            let session_id = update.session_id.clone();
            self.with(&session_id, move |cells| {
                cells.save(update).map(|()| ((), Write::Journals))
            })
        }

        fn forget(&self, session_id: &str, cell_id: u64) -> HostFuture<'static, ()> {
            let forgotten = self.with(session_id, move |cells| Ok(((), cells.forget(cell_id))));
            Box::pin(async move {
                if let Err(error) = forgotten.await {
                    nanocode_trace::warn!(
                        cell_id,
                        %error,
                        "a Code Mode cell journal could not be forgotten"
                    );
                }
            })
        }

        fn load(&self, session_id: &str) -> HostFuture<'static, Result<Vec<CellJournal>, String>> {
            self.with(session_id, |cells| Ok((cells.journals(), Write::None)))
        }

        fn save_stored(
            &self,
            session_id: &str,
            stored: String,
        ) -> HostFuture<'static, Result<(), String>> {
            self.with(session_id, move |cells| {
                let changed = cells.stored.as_deref() != Some(stored.as_str());
                cells.stored = Some(stored);
                Ok(((), if changed { Write::Stored } else { Write::None }))
            })
        }

        fn load_stored(
            &self,
            session_id: &str,
        ) -> HostFuture<'static, Result<Option<String>, String>> {
            self.with(session_id, |cells| Ok((cells.stored.clone(), Write::None)))
        }
    }
}

#[cfg(not(nanocode_gates_only))]
pub use inner::{Cells, GateCells, stored_session};
