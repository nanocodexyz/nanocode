use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap, VecDeque},
    sync::{
        Arc, LazyLock, OnceLock, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use djs_embed::{
    Builder, CallId, HostCall, Instance, JsonSink, Limits, Snapshot, Source, StringifyError, Throw,
    ValueRef,
};
use nanocode_cell_journal::{CellJournaling, JournalEntry, JournalWriter};
use nanocode_platform::Instant;
use nanocode_sync::{Atom, Slot};
use nanocode_tool_contracts::ToolOutputContent;
use serde::{Serialize, Serializer};
use serde_json::{Value, value::RawValue};

pub(crate) use crate::setup::{BOOTSTRAP_MODULE, NEXT, RUN_CELL};
use crate::{
    schema::CompiledSchema,
    setup::{
        CATALOG, CLEAR_TIMEOUT, CONTENT, EXIT, LOAD, NOTIFY, SET_TIMEOUT, SETTLE, SETTLED, STORE,
        SYNC_TOOL, TEXT, TOOL, VALUE, YIELD,
    },
};

pub enum RuntimeEvent {
    ToolCall {
        cell_id: u64,
        id: u64,
        name: String,
        input: Value,
        host: bool,
    },
    Notify {
        cell_id: u64,
        text: String,
    },
    Content {
        cell_id: u64,
        content: ToolOutputContent,
    },
    Yielded {
        cell_id: u64,
    },
    Done {
        cell_id: u64,
        stored: HashMap<String, Arc<RawValue>>,
    },
    Error {
        cell_id: u64,
        message: String,
        stored: HashMap<String, Arc<RawValue>>,
    },
    Held {
        cell_id: u64,
    },
    Waiting {
        cell_id: u64,
    },
    Replayed {
        cell_id: u64,
    },
    Diverged {
        cell_id: u64,
        reason: String,
    },
}

impl RuntimeEvent {
    pub const fn cell_id(&self) -> u64 {
        match self {
            Self::ToolCall { cell_id, .. }
            | Self::Notify { cell_id, .. }
            | Self::Content { cell_id, .. }
            | Self::Yielded { cell_id }
            | Self::Done { cell_id, .. }
            | Self::Error { cell_id, .. }
            | Self::Held { cell_id }
            | Self::Waiting { cell_id }
            | Self::Replayed { cell_id }
            | Self::Diverged { cell_id, .. } => *cell_id,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
static PER_CELL_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/code-mode.snap.deflate"));

#[cfg(target_arch = "wasm32")]
static BASE_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/djs-base.deflate"));

const PRELUDE_SCRIPT: &str = "nanocode:prelude";

#[derive(Clone)]
pub(crate) enum Unprepared {
    Prelude(String),
    Bootstrap(String),
}

fn bootstrap_error(message: impl std::fmt::Display) -> Unprepared {
    Unprepared::Bootstrap(format!(
        "failed to compile the embedded Code Mode bootstrap: {message}"
    ))
}

fn build(tools: &CellTools, prelude: Option<&str>, at_setup: bool) -> Result<Snapshot, Unprepared> {
    let Some(source) = prelude else {
        return per_cell_snapshot();
    };
    let defs = tools.definitions().map_err(bootstrap_error)?;
    stored(|| {
        let builder = crate::setup::builder(Some(defs), at_setup)
            .source(Source::script(
                PRELUDE_SCRIPT,
                format!("globalThis.__nanocodePrelude = function (tools, call, callSync) {{\n{source}\n}};\n"),
            ))
            .source(crate::setup::bootstrap().map_err(bootstrap_error)?);
        Ok(crate::setup::node(builder))
    })
}

fn per_cell_snapshot() -> Result<Snapshot, Unprepared> {
    static SHARED: OnceLock<Snapshot> = OnceLock::new();
    if let Some(snapshot) = SHARED.get() {
        return Ok(snapshot.clone());
    }
    let snapshot = match embedded(crate::setup::per_cell().map_err(bootstrap_error)?) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            nanocode_trace::warn!(%error, "the build-time Code Mode snapshot did not load; building it");
            stored(|| crate::setup::per_cell().map_err(bootstrap_error))?
        }
    };
    Ok(SHARED.get_or_init(|| snapshot).clone())
}

#[cfg(not(target_arch = "wasm32"))]
fn embedded(builder: Builder) -> Result<Snapshot, String> {
    static IMAGE: OnceLock<Box<[u8]>> = OnceLock::new();
    let image = if crate::sim::mutated(crate::sim::Mutation::ImageNotInflated) {
        PER_CELL_IMAGE
    } else if let Some(image) = IMAGE.get() {
        image
    } else {
        let unpacked = crate::image::unpack(PER_CELL_IMAGE)?;
        IMAGE.get_or_init(|| unpacked.into_boxed_slice())
    };
    Snapshot::from_static(builder, image).map_err(|e| e.to_string())
}

#[cfg(target_arch = "wasm32")]
fn embedded(_builder: Builder) -> Result<Snapshot, String> {
    Err("embedded snapshot disabled on wasm32".to_owned())
}

pub fn embedded_snapshot_loads() -> Result<(), String> {
    embedded(crate::setup::per_cell()?).map(drop)
}

fn stored(make: impl Fn() -> Result<Builder, Unprepared>) -> Result<Snapshot, Unprepared> {
    let mut builder = make()?;
    let Some(store) = SNAPSHOT_STORE.read(Clone::clone) else {
        return compile(builder);
    };
    let setup = builder.setup_hash();
    let load: djs_embed::StoreLoad = {
        let store = Arc::clone(&store);
        Arc::new(move || store.load(setup))
    };
    if let Some(bytes) = store.load(setup) {
        match Snapshot::from_store(builder, bytes, Arc::clone(&load)) {
            Ok(snapshot) => return Ok(snapshot),
            Err(error) => {
                nanocode_trace::warn!(%error, setup, "a stored Code Mode snapshot did not load; building it");
                builder = make()?;
            }
        }
    }
    let snapshot = compile(builder)?;
    store.save(setup, snapshot.to_bytes());
    Ok(snapshot.stored(load))
}

fn compile(builder: Builder) -> Result<Snapshot, Unprepared> {
    #[cfg(target_arch = "wasm32")]
    let built = builder.build_with_base(crate::image::unpack(BASE_IMAGE).map_err(bootstrap_error)?);
    #[cfg(not(target_arch = "wasm32"))]
    let built = builder.build();
    built.map_err(|error| match error {
        djs_embed::Error::Syntax { source, message } if source == PRELUDE_SCRIPT => {
            Unprepared::Prelude(format!(
                "failed to compile the Code Mode prelude: {message}"
            ))
        }
        error => bootstrap_error(error),
    })
}

pub(crate) struct Prepared {
    tools: Weak<CellTools>,
    definitions: Box<str>,
    prelude: Option<Arc<str>>,
    pub(crate) prelude_in_cell: bool,
    snapshot: Snapshot,
    spares: Box<[Slot<Instance>]>,
}

static CELL_MEMORY: LazyLock<AtomicUsize> =
    LazyLock::new(|| AtomicUsize::new(machine_cell_memory()));

pub trait SnapshotStore: Send + Sync {
    fn load(&self, setup: u64) -> Option<Vec<u8>>;
    fn save(&self, setup: u64, bytes: Vec<u8>);
}

static SNAPSHOT_STORE: LazyLock<Atom<Option<Arc<dyn SnapshotStore>>>> =
    LazyLock::new(Atom::default);

pub fn set_snapshot_store(store: Option<Arc<dyn SnapshotStore>>) {
    SNAPSHOT_STORE.set(store);
}

pub fn set_cell_memory(bytes: usize) {
    CELL_MEMORY.store(bytes, Ordering::Relaxed);
}

pub fn cell_memory() -> usize {
    CELL_MEMORY.load(Ordering::Relaxed)
}

impl Prepared {
    fn new(
        tools: Weak<CellTools>,
        definitions: Box<str>,
        prelude: Option<Arc<str>>,
        prelude_in_cell: bool,
        snapshot: Snapshot,
    ) -> Arc<Self> {
        let count = if snapshot.is_stored() {
            0
        } else {
            std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
        };
        Arc::new(Self {
            tools,
            definitions,
            prelude,
            prelude_in_cell,
            snapshot,
            spares: (0..count).map(|_| Slot::default()).collect(),
        })
    }

    pub(crate) fn instance(&self) -> Result<Instance, djs_embed::Error> {
        let memory = CELL_MEMORY.load(Ordering::Relaxed);
        self.spare()
            .filter(|s| s.limits().memory == memory)
            .map_or_else(
                || {
                    self.snapshot.instantiate(Limits {
                        memory,
                        fuel: u64::MAX,
                        ..Limits::default()
                    })
                },
                Ok,
            )
    }

    pub(crate) fn spare(&self) -> Option<Instance> {
        self.spares.iter().find_map(Slot::take)
    }

    pub(crate) fn recycle(&self, mut instance: Instance) {
        if !self.spares.is_empty() && matches!(instance.reset_written(), Ok(true)) {
            self.keep(instance);
        }
    }

    pub(crate) fn keep(&self, mut instance: Instance) {
        for slot in self.spares.iter().filter(|s| s.is_empty()) {
            match slot.put(instance) {
                Some(displaced) => instance = displaced,
                None => return,
            }
        }
    }
}

fn with_prelude(tools: &CellTools, prelude: &Arc<str>) -> Result<(Snapshot, bool), Unprepared> {
    static IN_CELL: OnceLock<Atom<Vec<Weak<str>>>> = OnceLock::new();
    let in_cell = IN_CELL.get_or_init(Atom::default);
    let known = in_cell.read(|list| {
        list.iter()
            .filter_map(Weak::upgrade)
            .any(|k| Arc::ptr_eq(&k, prelude) || *k == **prelude)
    });
    if !known {
        match build(tools, Some(prelude), true) {
            Ok(snapshot) => return Ok((snapshot, false)),
            Err(err @ Unprepared::Prelude(_)) => return Err(err),
            Err(Unprepared::Bootstrap(_)) => in_cell.update(|list| {
                list.retain(|k| k.strong_count() > 0);
                list.push(Arc::downgrade(prelude));
            }),
        }
    }
    build(tools, Some(prelude), false).map(|s| (s, true))
}

pub(crate) fn prepared(
    tools: &Arc<CellTools>,
    prelude: Option<&Arc<str>>,
) -> Result<Arc<Prepared>, Unprepared> {
    let Some(prelude) = prelude else {
        static SHARED_PREPARED: OnceLock<Arc<Prepared>> = OnceLock::new();
        if let Some(p) = SHARED_PREPARED.get() {
            return Ok(Arc::clone(p));
        }
        let p = Prepared::new(
            Weak::new(),
            Box::from(""),
            None,
            false,
            per_cell_snapshot()?,
        );
        return Ok(Arc::clone(SHARED_PREPARED.get_or_init(|| p)));
    };
    static SNAPSHOTS: OnceLock<Atom<Vec<Arc<Prepared>>>> = OnceLock::new();
    let snapshots = SNAPSHOTS.get_or_init(Atom::default);
    let defs = tools.definitions().map_err(bootstrap_error)?;
    let find = |list: &Vec<Arc<Prepared>>| {
        list.iter().position(|p| {
            (std::ptr::eq(p.tools.as_ptr(), Arc::as_ptr(tools)) || &*p.definitions == defs)
                && p.prelude.as_deref() == Some(&**prelude)
        })
    };
    if let Some((last, found)) =
        snapshots.read(|l| find(l).map(|i| (i + 1 == l.len(), Arc::clone(&l[i]))))
    {
        if last {
            return Ok(found);
        }
        if let Some(p) = snapshots.update(|l| {
            let p = l.remove(find(l)?);
            l.push(Arc::clone(&p));
            Some(p)
        }) {
            return Ok(p);
        }
    }
    let (snapshot, in_cell) = with_prelude(tools, prelude)?;
    let created = Prepared::new(
        Arc::downgrade(tools),
        defs.into(),
        Some(Arc::clone(prelude)),
        in_cell,
        snapshot,
    );
    Ok(snapshots.update(|l| match find(l) {
        Some(i) => Arc::clone(&l[i]),
        None => {
            let recent = l.pop();
            l.retain(|p| p.tools.strong_count() > 0);
            l.extend(recent);
            l.push(Arc::clone(&created));
            Arc::clone(&created)
        }
    }))
}

pub(crate) enum Reply<'a> {
    Nothing,
    Number(f64),
    Text(Cow<'a, str>),
    Lossy(Vec<u8>),
    Bytes(Vec<u8>),
    Promise(u64),
    Block(u64),
    Settle {
        call: CallId,
        fulfilled: bool,
        handled: bool,
    },
}

pub(crate) struct PendingTool {
    pub(crate) call: Option<CallId>,
    pub(crate) host: bool,
    pub(crate) name: String,
}

struct PendingTimeout {
    deadline: Option<Instant>,
    planned: Option<(u64, u64)>,
}

struct Replay {
    entries: Vec<JournalEntry>,
    pos: usize,
    diverged: Option<String>,
}

enum Expectation {
    Live(JournalEntry),
    Replayed(JournalEntry),
    Diverged,
}

pub(crate) enum Replaying {
    Live,
    Input(JournalEntry),
    Diverged(String),
}

struct Clock(Instant);

impl Default for Clock {
    fn default() -> Self {
        Self(nanocode_platform::now())
    }
}

#[derive(Default)]
pub(crate) struct ExecutionState {
    pub(crate) execution_id: u64,
    pub(crate) events: VecDeque<RuntimeEvent>,
    stored: HashMap<String, Arc<RawValue>>,
    pub(crate) written: HashMap<String, Arc<RawValue>>,
    tools: Option<Arc<CellTools>>,
    pub(crate) pending_tools: HashMap<u64, PendingTool>,
    pub(crate) settles: HashMap<u64, (CallId, bool)>,
    pending_timeouts: HashMap<u64, PendingTimeout>,
    timeout_order: BTreeSet<(Instant, u64)>,
    next_tool_id: u64,
    next_timeout_id: u64,
    pending_text: Option<String>,
    journal: Option<JournalWriter>,
    replay: Option<Replay>,
    pub(crate) settling: Option<Option<String>>,
    pub(crate) exited: Option<Option<String>>,
    started: Clock,
    monotonic_base: f64,
    monotonic_floor: f64,
}

impl ExecutionState {
    pub(crate) fn begin(
        &mut self,
        execution_id: u64,
        stored: HashMap<String, Arc<RawValue>>,
        tools: Arc<CellTools>,
        journaling: Option<CellJournaling>,
    ) {
        let (journal, replay, monotonic_base) = journaling.map_or((None, None, 0.0), |j| {
            let base = j
                .started_at_ms
                .filter(|_| j.replay.is_some())
                .map_or(0.0, |ms| wall_since(ms).as_secs_f64() * 1000.0);
            let replay = j.replay.map(|entries| Replay {
                entries,
                pos: 0,
                diverged: None,
            });
            (Some(j.journal.writer()), replay, base)
        });
        let events = std::mem::take(&mut self.events);
        *self = Self {
            execution_id,
            events,
            stored,
            tools: Some(tools),
            journal,
            replay,
            monotonic_base,
            ..Self::default()
        };
    }

    pub(crate) fn clear(&mut self) {
        self.tools = None;
        self.pending_tools.clear();
        self.settles.clear();
        self.pending_timeouts.clear();
        self.timeout_order.clear();
        self.journal = None;
        self.replay = None;
    }

    pub(crate) const fn journaling(&self) -> bool {
        self.journal.is_some() || self.replay.is_some()
    }

    fn record(&mut self, entry: JournalEntry, weight: usize) {
        if let Some(j) = &mut self.journal {
            j.record(entry, weight);
        }
    }

    fn expect(&mut self, wanted: JournalEntry, weight: usize) -> Expectation {
        if self
            .replay
            .as_ref()
            .is_some_and(|r| r.diverged.is_none() && r.pos >= r.entries.len())
        {
            self.finish_replay();
        }
        let Some(replay) = self.replay.as_mut() else {
            if self.journal.is_some() {
                self.record(wanted.clone(), weight);
            }
            return Expectation::Live(wanted);
        };
        if replay.diverged.is_some() {
            return Expectation::Diverged;
        }
        match replay.entries.get(replay.pos).cloned() {
            Some(found) if found.same_step(&wanted) => {
                replay.pos += 1;
                self.record(found.clone(), weight);
                Expectation::Replayed(found)
            }
            found => {
                replay.diverged = Some(match found.as_ref() {
                    Some(f) => format!(
                        "at journal entry {} the script reached {} where the journal recorded {}",
                        replay.pos,
                        wanted.describe(),
                        f.describe()
                    ),
                    None => format!(
                        "the script reached {} past the journal's end",
                        wanted.describe()
                    ),
                });
                Expectation::Diverged
            }
        }
    }

    fn finish_replay(&mut self) {
        if self.replay.take().is_none() {
            return;
        }
        let now = nanocode_platform::now();
        for (&id, timeout) in &mut self.pending_timeouts {
            if let Some((at_ms, delay_ms)) = timeout.planned.take() {
                let due = Duration::from_millis(delay_ms.saturating_add(1))
                    .saturating_sub(wall_since(at_ms));
                timeout.deadline = now.checked_add(due);
                if let Some(d) = timeout.deadline {
                    self.timeout_order.insert((d, id));
                }
            }
        }
        self.send(RuntimeEvent::Replayed {
            cell_id: self.execution_id,
        });
    }

    pub(crate) fn replaying(&mut self, finished: bool) -> Replaying {
        let Some(replay) = self.replay.as_ref() else {
            return Replaying::Live;
        };
        if let Some(reason) = &replay.diverged {
            return Replaying::Diverged(reason.clone());
        }
        let pos = replay.pos;
        let Some(entry) = replay.entries.get(pos).cloned() else {
            self.finish_replay();
            return Replaying::Live;
        };
        if finished {
            return Replaying::Diverged(format!(
                "the script finished before journal entry {pos} ({})",
                entry.describe()
            ));
        }
        let known = match &entry {
            JournalEntry::Result { id, .. } => self.pending_tools.contains_key(id),
            JournalEntry::Timer { id } => self.pending_timeouts.contains_key(id),
            _ => false,
        };
        if !known {
            return Replaying::Diverged(format!(
                "the script did not reach {} that the journal recorded at entry {pos}",
                entry.describe()
            ));
        }
        if let Some(r) = self.replay.as_mut() {
            r.pos += 1;
        }
        Replaying::Input(entry)
    }

    pub(crate) fn random_bytes(&mut self, live: Vec<u8>) -> Vec<u8> {
        if !self.journaling() {
            return live;
        }
        let len = live.len();
        match self.expect(JournalEntry::Bytes { data: live }, len) {
            Expectation::Live(JournalEntry::Bytes { data })
            | Expectation::Replayed(JournalEntry::Bytes { data }) => data,
            _ => vec![0; len],
        }
    }

    pub(crate) fn send(&mut self, event: RuntimeEvent) {
        self.flush_text();
        if let Some(j) = &mut self.journal {
            j.publish();
        }
        self.events.push_back(event);
    }

    pub(crate) fn flush_text(&mut self) {
        if let Some(text) = self.pending_text.take() {
            self.events.push_back(RuntimeEvent::Content {
                cell_id: self.execution_id,
                content: ToolOutputContent::InputText { text },
            });
        }
    }

    fn push_text(&mut self, text: String) {
        let text = without_data_urls(text);
        match &mut self.pending_text {
            Some(buf) => {
                buf.push('\n');
                buf.push_str(&text);
            }
            slot => *slot = Some(text),
        }
        if self
            .pending_text
            .as_ref()
            .is_some_and(|b| b.len() >= 64 * 1024)
        {
            self.flush_text();
        }
    }

    pub(crate) fn host_call(&mut self, call: &HostCall<'_>) -> Result<Reply<'_>, Throw> {
        let num = |i| call.arg(i).as_number().unwrap_or(0.0);
        let flag = |i| call.arg(i).as_bool().unwrap_or(false);
        match call.fn_id() {
            id @ (TOOL | SYNC_TOOL) => {
                let name = call
                    .arg(0)
                    .as_str()
                    .ok_or_else(|| Throw::type_error("argument 0 must be a string"))?;
                let Some((input, weight)) = decode_tool_arg(call.arg(1), flag(3))? else {
                    return Ok(Reply::Nothing);
                };
                let tool_id = self.tool(&name, input, weight, flag(2))?;
                Ok(if id == TOOL {
                    Reply::Promise(tool_id)
                } else {
                    Reply::Block(tool_id)
                })
            }
            CONTENT => self.content(&text(call, 0)?).map(|()| Reply::Nothing),
            TEXT => {
                self.push_text(text(call, 0)?);
                Ok(Reply::Nothing)
            }
            LOAD => Ok(self
                .stored
                .get(&text(call, 0)?)
                .map_or(Reply::Nothing, |v| Reply::Text(Cow::Borrowed(v.get())))),
            STORE => {
                let (key, encoded) = (text(call, 0)?, text(call, 1)?);
                let value = serde_json::from_str::<Value>(&encoded)
                    .and_then(|_| RawValue::from_string(encoded))
                    .map_err(|e| {
                        Throw::type_error(format!(
                            "Unable to store {}: {e}",
                            Value::from(key.as_str())
                        ))
                    })?;
                self.written.insert(key, Arc::from(value));
                Ok(Reply::Nothing)
            }
            NOTIFY => {
                let text = without_data_urls(text(call, 0)?);
                self.send(RuntimeEvent::Notify {
                    cell_id: self.execution_id,
                    text,
                });
                Ok(Reply::Nothing)
            }
            YIELD => {
                self.send(RuntimeEvent::Yielded {
                    cell_id: self.execution_id,
                });
                Ok(Reply::Nothing)
            }
            SET_TIMEOUT => Ok(Reply::Number(
                self.set_timeout(normalize_delay_ms(num(0))) as f64
            )),
            CLEAR_TIMEOUT => {
                let id = normalize_delay_ms(num(0));
                if let Some(d) = self.pending_timeouts.remove(&id).and_then(|t| t.deadline) {
                    self.timeout_order.remove(&(d, id));
                }
                Ok(Reply::Nothing)
            }
            VALUE => {
                let kind = num(0) as u8;
                let live = match kind {
                    0 => wall_ms() as f64,
                    1 => {
                        self.monotonic_base
                            + nanocode_platform::elapsed(self.started.0).as_secs_f64() * 1000.0
                    }
                    _ => num(1),
                };
                Ok(Reply::Number(self.value(kind, live)))
            }
            id @ (SETTLED | EXIT) => {
                let arg = call.arg(0);
                let err = (!(arg.is_undefined() || arg.is_null()))
                    .then(|| text(call, 0))
                    .transpose()?;
                *(if id == SETTLED {
                    &mut self.settling
                } else {
                    &mut self.exited
                }) = Some(err);
                Ok(Reply::Nothing)
            }
            SETTLE => {
                let fulfilled = flag(2);
                Ok(self
                    .settles
                    .remove(&(num(0) as u64))
                    .map_or(Reply::Nothing, |(call, host)| Reply::Settle {
                        call,
                        fulfilled,
                        handled: !host && !fulfilled,
                    }))
            }
            CATALOG => match self.tools.as_ref() {
                Some(tools) => tools
                    .catalog(num(0) as u8)
                    .map(Reply::Text)
                    .map_err(Throw::type_error),
                None => Ok(Reply::Nothing),
            },
            _ => crate::bytes::host_call(self, call),
        }
    }

    fn resolve_tool_input(
        &self,
        name: &str,
        decoded: Option<Value>,
        host: bool,
    ) -> Result<(String, Value), Throw> {
        let Some(tools) = (!host).then_some(self.tools.as_ref()).flatten() else {
            return Ok((name.to_owned(), decoded.unwrap_or(Value::Null)));
        };
        if let Some(meta) = tools.by_name.get(name) {
            let input = decoded.unwrap_or_else(|| {
                if meta.is_function {
                    Value::Object(serde_json::Map::new())
                } else {
                    Value::Null
                }
            });
            if let Some(schema) = meta.schema(&tools.tools)
                && let Err(reason) = schema.validate_root(&input)
            {
                return Err(Throw::type_error(format!(
                    "Invalid arguments for tool {name}: {reason}"
                )));
            }
            return Ok((meta.tool_name.clone(), input));
        }
        if let Some((prefix, method)) = split_mcp_deferred(name)
            && let Some(caller) = tools.mcp_callers.get(prefix)
        {
            let args = decoded
                .filter(|v| !v.is_null())
                .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
            let mut map = serde_json::Map::with_capacity(2);
            map.insert("name".into(), Value::String(method.into()));
            map.insert("arguments".into(), args);
            return Ok((caller.clone(), Value::Object(map)));
        }
        Ok((name.to_owned(), decoded.unwrap_or(Value::Null)))
    }

    fn tool(
        &mut self,
        name: &str,
        decoded: Option<Value>,
        weight_hint: usize,
        host: bool,
    ) -> Result<u64, Throw> {
        let (name, input) = self.resolve_tool_input(name, decoded, host)?;
        self.next_tool_id = self.next_tool_id.saturating_add(1);
        let id = self.next_tool_id;
        self.pending_tools.insert(
            id,
            PendingTool {
                call: None,
                host,
                name: name.clone(),
            },
        );
        let live = if !self.journaling() {
            Some((name, input, host))
        } else {
            let weight = name.len().saturating_add(weight_hint);
            match self.expect(
                JournalEntry::Call {
                    id,
                    name,
                    input,
                    host,
                },
                weight,
            ) {
                Expectation::Live(JournalEntry::Call {
                    name, input, host, ..
                }) => Some((name, input, host)),
                Expectation::Live(_) | Expectation::Replayed(_) => {
                    self.flush_text();
                    None
                }
                Expectation::Diverged => None,
            }
        };
        if let Some((name, input, host)) = live {
            self.send(RuntimeEvent::ToolCall {
                cell_id: self.execution_id,
                id,
                name,
                input,
                host,
            });
        }
        Ok(id)
    }

    fn content(&mut self, content_json: &str) -> Result<(), Throw> {
        let mut content: ToolOutputContent = serde_json::from_str(content_json)
            .map_err(|e| Throw::type_error(format!("invalid output content: {e}")))?;
        if let ToolOutputContent::InputAudio { ref audio_url } = content
            && wav_duration_seconds(audio_url).is_some_and(|d| d < 0.025)
        {
            content = ToolOutputContent::InputText {
                text: "Audio output omitted because the clip is shorter than 25 ms; use a longer clip.".into(),
            };
        }
        match content {
            ToolOutputContent::InputText { text } => self.push_text(text),
            content => self.send(RuntimeEvent::Content {
                cell_id: self.execution_id,
                content,
            }),
        }
        Ok(())
    }

    fn set_timeout(&mut self, delay_ms: u64) -> u64 {
        self.next_timeout_id = self.next_timeout_id.saturating_add(1);
        let id = self.next_timeout_id;
        let mut deadline = nanocode_platform::now().checked_add(Duration::from_millis(delay_ms));
        let mut planned = None;
        if self.journaling() {
            match self.expect(
                JournalEntry::Timeout {
                    id,
                    delay_ms,
                    at_ms: wall_ms(),
                },
                0,
            ) {
                Expectation::Replayed(JournalEntry::Timeout { at_ms, .. }) => {
                    planned = Some((at_ms, delay_ms));
                    deadline = None;
                }
                Expectation::Diverged => deadline = None,
                _ => {}
            }
        }
        if let Some(d) = deadline {
            self.timeout_order.insert((d, id));
        }
        self.pending_timeouts
            .insert(id, PendingTimeout { deadline, planned });
        id
    }

    fn value(&mut self, kind: u8, live: f64) -> f64 {
        if !self.journaling() {
            return live;
        }
        let wanted = match kind {
            0 => JournalEntry::Clock { value: live },
            1 => JournalEntry::Monotonic {
                value: live.max(self.monotonic_floor),
            },
            _ => JournalEntry::Random { value: live },
        };
        match self.expect(wanted, 0) {
            Expectation::Replayed(JournalEntry::Monotonic { value })
            | Expectation::Live(JournalEntry::Monotonic { value }) => {
                self.monotonic_floor = value;
                value
            }
            Expectation::Replayed(
                JournalEntry::Clock { value } | JournalEntry::Random { value },
            ) => value,
            _ => live,
        }
    }

    pub(crate) fn resolve_tool(
        &mut self,
        id: u64,
        encoded: &str,
        success: bool,
    ) -> Result<PendingTool, String> {
        let tool = self.pending_tools.remove(&id).ok_or_else(|| {
            format!("embedded Code Mode received a result for unknown tool call {id}")
        })?;
        if self.journal.is_some() {
            self.record(
                JournalEntry::Result {
                    id,
                    encoded: encoded.to_owned(),
                    success,
                },
                encoded.len(),
            );
        }
        Ok(tool)
    }

    pub(crate) fn fire_timeout(&mut self, id: u64) -> bool {
        let Some(timeout) = self.pending_timeouts.remove(&id) else {
            return false;
        };
        if let Some(d) = timeout.deadline {
            self.timeout_order.remove(&(d, id));
        }
        self.record(JournalEntry::Timer { id }, 0);
        true
    }

    pub(crate) fn next_timeout_wait(&self) -> Option<Duration> {
        let now = nanocode_platform::now();
        self.timeout_order
            .first()
            .map(|(d, _)| d.saturating_duration_since(now))
    }

    pub(crate) fn next_due_timeout(&self, at: Instant) -> Option<u64> {
        self.timeout_order
            .first()
            .filter(|(d, _)| *d <= at)
            .map(|(_, id)| *id)
    }

    pub(crate) fn send_terminal(&mut self, error: Option<String>) {
        let (cell_id, stored) = (self.execution_id, std::mem::take(&mut self.written));
        self.send(match error {
            None => RuntimeEvent::Done { cell_id, stored },
            Some(message) => RuntimeEvent::Error {
                cell_id,
                message,
                stored,
            },
        });
    }

    pub(crate) fn send_waiting(&mut self, checkpoint_only: bool) {
        let ready = if checkpoint_only {
            self.replay.is_none()
                && self
                    .journal
                    .as_ref()
                    .is_some_and(JournalWriter::unpublished)
        } else {
            self.journal.is_some()
        };
        if ready {
            self.send(RuntimeEvent::Waiting {
                cell_id: self.execution_id,
            });
        }
    }
}

fn without_data_urls(text: String) -> String {
    const SCHEME: &str = "data:";
    const MARK: &str = ";base64,";
    const MAX_PART: usize = 127;
    let valid = |p: &str| {
        !p.is_empty()
            && p.len() <= MAX_PART
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
    };
    let (mut out, mut from, mut search) = (String::new(), 0, 0);
    while let Some(found) = text[search..].find(SCHEME) {
        let media = search + found + SCHEME.len();
        let end = text.floor_char_boundary((media + MAX_PART * 2 + 1 + MARK.len()).min(text.len()));
        let window = &text[media..end];
        let Some(mark) = window.find(MARK).filter(|&m| {
            window[..m]
                .split_once('/')
                .is_some_and(|(a, b)| valid(a) && valid(b))
        }) else {
            search = media;
            continue;
        };
        let kind = window[..mark].to_ascii_lowercase();
        let start = media + mark + MARK.len();
        let length = text.as_bytes()[start..]
            .iter()
            .take_while(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_')
            })
            .count();
        let advice = if kind.starts_with("image/") {
            "pass the value to image() to see it"
        } else if kind.starts_with("audio/") {
            "pass the value to audio() to hear it"
        } else {
            "write it to a file to use it"
        };
        let note = format!("[{length} base64 characters not printed as text; {advice}]");
        if length > note.len() {
            out.push_str(&text[from..start]);
            out.push_str(&note);
            from = start + length;
        }
        search = start + length;
    }
    if from == 0 {
        return text;
    }
    out.push_str(&text[from..]);
    out
}

pub(crate) fn text(call: &HostCall<'_>, index: usize) -> Result<String, Throw> {
    call.arg(index)
        .as_str()
        .map(Cow::into_owned)
        .ok_or_else(|| Throw::type_error(format!("argument {index} must be a string")))
}

fn wall_since(at_ms: u64) -> Duration {
    nanocode_platform::UNIX_EPOCH
        .checked_add(Duration::from_millis(at_ms))
        .and_then(|at| nanocode_platform::system_time().duration_since(at).ok())
        .unwrap_or_default()
}

fn wall_ms() -> u64 {
    nanocode_platform::system_time()
        .duration_since(nanocode_platform::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

struct ToolMeta {
    tool_name: String,
    is_function: bool,
    raw_index: usize,
    input_schema: OnceLock<Option<Box<CompiledSchema>>>,
    output_schema: OnceLock<Option<Box<CompiledSchema>>>,
}

impl ToolMeta {
    fn cached_schema<'a>(
        &'a self,
        tools: &[Arc<Value>],
        slot: &'a OnceLock<Option<Box<CompiledSchema>>>,
        field: &str,
    ) -> Option<&'a CompiledSchema> {
        slot.get_or_init(|| {
            tools
                .get(self.raw_index)?
                .get(field)
                .and_then(CompiledSchema::compile)
                .map(Box::new)
        })
        .as_deref()
    }

    fn schema(&self, tools: &[Arc<Value>]) -> Option<&CompiledSchema> {
        self.is_function
            .then(|| self.cached_schema(tools, &self.input_schema, "input_schema"))
            .flatten()
    }
}

fn split_mcp_deferred(name: &str) -> Option<(&str, &str)> {
    let split = 7 + name.strip_prefix("mcp__")?.find("__").filter(|&s| s > 0)?;
    (split < name.len()).then_some((&name[..split], &name[split..]))
}

pub struct CellTools {
    definitions: OnceLock<String>,
    tools: Arc<[Arc<Value>]>,
    by_name: HashMap<String, ToolMeta>,
    mcp_callers: HashMap<String, String>,
}

const DESCRIPTION_FIELD: &str = "description";
const SCHEMA_FIELDS: [&str; 2] = ["input_schema", "output_schema"];

impl CellTools {
    pub fn encode(tools: &[Value]) -> Result<Self, String> {
        Self::shared(tools.iter().cloned().map(Arc::new).collect())
    }

    pub fn shared(tools: Arc<[Arc<Value>]>) -> Result<Self, String> {
        let (mut by_name, mut mcp_callers) = (HashMap::with_capacity(tools.len()), HashMap::new());
        for (raw_index, tool) in tools.iter().enumerate() {
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            let tool_name = tool
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or(name)
                .to_owned();
            if let Some(prefix) = name.strip_suffix("call_tool")
                && prefix.starts_with("mcp__")
                && prefix.ends_with("__")
                && prefix.len() > 7
            {
                mcp_callers.insert(prefix.to_owned(), tool_name.clone());
            }
            by_name.insert(
                name.to_owned(),
                ToolMeta {
                    tool_name,
                    is_function: tool.get("kind").and_then(Value::as_str) == Some("function"),
                    raw_index,
                    input_schema: OnceLock::new(),
                    output_schema: OnceLock::new(),
                },
            );
        }
        Ok(Self {
            definitions: OnceLock::new(),
            tools,
            by_name,
            mcp_callers,
        })
    }

    pub(crate) fn schema_for(&self, name: &str) -> Option<(&CompiledSchema, bool)> {
        let meta = self.by_name.get(name)?;
        Some((meta.schema(&self.tools)?, meta.is_function))
    }

    pub(crate) fn output_schema_for(&self, name: &str) -> Option<&CompiledSchema> {
        let meta = self.by_name.get(name)?;
        meta.cached_schema(&self.tools, &meta.output_schema, "output_schema")
    }

    fn definitions(&self) -> Result<&str, String> {
        if let Some(defs) = self.definitions.get() {
            return Ok(defs.as_str());
        }
        struct Definition<'a>(&'a Value);
        impl Serialize for Definition<'_> {
            fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                match self.0 {
                    Value::Object(fields) => s.collect_map(fields.iter().filter(|(k, _)| {
                        *k != DESCRIPTION_FIELD && !SCHEMA_FIELDS.contains(&k.as_str())
                    })),
                    other => other.serialize(s),
                }
            }
        }
        let encoded = encode_tool_json(
            "metadata",
            &self.tools.iter().map(|t| Definition(t)).collect::<Vec<_>>(),
        )?;
        Ok(self.definitions.get_or_init(|| encoded).as_str())
    }

    fn catalog(&self, kind: u8) -> Result<Cow<'_, str>, String> {
        match kind {
            2 => self.definitions().map(Cow::Borrowed),
            1 => encode_tool_json(
                "schemas",
                &self
                    .tools
                    .iter()
                    .map(|t| SCHEMA_FIELDS.map(|f| t.get(f).unwrap_or(&Value::Null)))
                    .collect::<Vec<_>>(),
            )
            .map(Cow::Owned),
            _ => encode_tool_json(
                "descriptions",
                &self
                    .tools
                    .iter()
                    .map(|t| t.get(DESCRIPTION_FIELD).unwrap_or(&Value::Null))
                    .collect::<Vec<_>>(),
            )
            .map(Cow::Owned),
        }
    }
}

fn encode_tool_json(label: &str, value: &impl Serialize) -> Result<String, String> {
    serde_json::to_string(value)
        .map_err(|e| format!("failed to encode Code Mode tool {label}: {e}"))
}

fn normalize_delay_ms(value: f64) -> u64 {
    if !value.is_finite() || value <= 0.0 {
        0
    } else {
        value.trunc() as u64
    }
}

enum SinkFrame {
    Array(Vec<Value>),
    Object(serde_json::Map<String, Value>, Option<String>),
}

#[derive(Default)]
struct ValueSink {
    stack: Vec<SinkFrame>,
    root: Option<Value>,
    weight: usize,
}

impl ValueSink {
    fn push(&mut self, v: Value, w: usize) {
        self.weight += w;
        match self.stack.last_mut() {
            Some(SinkFrame::Array(arr)) => arr.push(v),
            Some(SinkFrame::Object(map, key)) => {
                if let Some(k) = key.take() {
                    map.insert(k, v);
                }
            }
            None => self.root = Some(v),
        }
    }

    fn set_key(&mut self, k: String, w: usize) {
        self.weight += w + 3;
        if let Some(SinkFrame::Object(_, key)) = self.stack.last_mut() {
            *key = Some(k);
        }
    }

    fn decode_latin1(bytes: &[u8]) -> String {
        if bytes.is_ascii()
            && let Ok(s) = std::str::from_utf8(bytes)
        {
            return s.to_owned();
        }
        bytes.iter().map(|&b| b as char).collect()
    }

    fn decode_utf16(bytes: &[u8]) -> String {
        char::decode_utf16(
            bytes
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]])),
        )
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
    }
}

impl JsonSink for ValueSink {
    fn null(&mut self) {
        self.push(Value::Null, 4);
    }
    fn bool(&mut self, v: bool) {
        self.push(Value::Bool(v), if v { 4 } else { 5 });
    }
    fn int(&mut self, v: i32) {
        self.push(Value::Number(v.into()), 6);
    }
    fn float(&mut self, v: f64) {
        self.push(
            serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number),
            12,
        );
    }
    fn str_latin1(&mut self, b: &[u8]) {
        self.push(Value::String(Self::decode_latin1(b)), b.len() + 2);
    }
    fn str_utf8(&mut self, s: &str) {
        self.push(Value::String(s.to_owned()), s.len() + 2);
    }
    fn str_utf16(&mut self, b: &[u8]) {
        self.push(Value::String(Self::decode_utf16(b)), b.len() + 2);
    }
    fn start_array(&mut self, len: usize) {
        self.weight += 2;
        self.stack.push(SinkFrame::Array(Vec::with_capacity(len)));
    }
    fn end_array(&mut self) {
        if let Some(SinkFrame::Array(arr)) = self.stack.pop() {
            self.push(Value::Array(arr), 0);
        }
    }
    fn start_object(&mut self, len: usize) {
        self.weight += 2;
        self.stack
            .push(SinkFrame::Object(serde_json::Map::with_capacity(len), None));
    }
    fn key_latin1(&mut self, b: &[u8]) {
        self.set_key(Self::decode_latin1(b), b.len());
    }
    fn key_utf16(&mut self, b: &[u8]) {
        self.set_key(Self::decode_utf16(b), b.len());
    }
    fn end_object(&mut self) {
        if let Some(SinkFrame::Object(map, _)) = self.stack.pop() {
            self.push(Value::Object(map), 0);
        }
    }
}

fn decode_tool_arg(
    arg: ValueRef<'_>,
    preencoded: bool,
) -> Result<Option<(Option<Value>, usize)>, Throw> {
    if arg.is_undefined() {
        return Ok(Some((None, 4)));
    }
    if preencoded {
        let json = arg
            .as_str()
            .ok_or_else(|| Throw::type_error("argument 1 must be a string"))?;
        let val = serde_json::from_str(&json)
            .map_err(|e| Throw::type_error(format!("invalid tool input: {e}")))?;
        return Ok(Some((Some(val), json.len())));
    }
    let mut sink = ValueSink {
        stack: Vec::with_capacity(8),
        ..ValueSink::default()
    };
    match arg.visit_json(&mut sink) {
        Ok(true) => Ok(Some((Some(sink.root.unwrap_or(Value::Null)), sink.weight))),
        Ok(false) => Err(Throw::type_error("argument 1 must be a string")),
        Err(StringifyError::BigInt) => {
            Err(Throw::type_error("Do not know how to serialize a BigInt"))
        }
        Err(StringifyError::Circular) => {
            Err(Throw::type_error("Converting circular structure to JSON"))
        }
        Err(StringifyError::Slow) => Ok(None),
        Err(StringifyError::StackOverflow) => {
            Err(Throw::range_error("Maximum call stack size exceeded"))
        }
        Err(StringifyError::Heap(_)) => Err(Throw::error("out of memory")),
    }
}

fn wav_duration_seconds(audio_url: &str) -> Option<f64> {
    let (meta, payload) = audio_url.split_once(',')?;
    if !meta
        .split(';')
        .skip(1)
        .any(|p| p.eq_ignore_ascii_case("base64"))
        || payload.len() > (50 * 1024 * 1024usize).div_ceil(3) * 4
    {
        return None;
    }
    let bytes = nanocode_sys::base64::STANDARD.decode(payload).ok()?;
    if bytes.get(..4)? != b"RIFF" || bytes.get(8..12)? != b"WAVE" {
        return None;
    }
    let le16 = |b: &[u8], o: usize| Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?));
    let le32 = |b: &[u8], o: usize| Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?));
    let (mut chunks, mut format) = (bytes.get(12..)?, None);
    while chunks.len() >= 8 {
        let size = le32(chunks, 4)? as usize;
        let rem = &chunks[8..];
        let chunk = &rem[..size.min(rem.len())];
        match &chunks[..4] {
            b"fmt " => {
                let mut enc = le16(chunk, 0)?;
                if enc == 0xfffe {
                    if chunk.get(26..40)?
                        != [0, 0, 0, 0, 0x10, 0, 0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]
                    {
                        return None;
                    }
                    enc = le16(chunk, 24)?;
                }
                let (rate, align) = (le32(chunk, 4)?, le16(chunk, 12)?);
                if !matches!(enc, 1 | 3) || rate == 0 || align == 0 {
                    return None;
                }
                format = Some((rate, align));
            }
            b"data" => {
                let (rate, align) = format?;
                return Some((chunk.len() / usize::from(align)) as f64 / f64::from(rate));
            }
            _ => {}
        }
        chunks = rem.get(size.checked_add(size % 2)?..)?;
    }
    None
}

fn machine_cell_memory() -> usize {
    available_memory()
        .and_then(|b| usize::try_from(b / 2).ok())
        .unwrap_or(usize::MAX)
}

#[cfg(target_os = "linux")]
fn available_memory() -> Option<u64> {
    use std::{fs, path::Path};
    let parse = |text: &str, pre: &str, suf: &str| {
        text.lines().find_map(|l| {
            l.strip_prefix(pre)?
                .trim()
                .strip_suffix(suf)?
                .trim()
                .parse::<u64>()
                .ok()
        })
    };
    let machine = parse(
        &fs::read_to_string("/proc/meminfo").ok()?,
        "MemAvailable:",
        "kB",
    )?
    .checked_mul(1024)?;
    let cgroups = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    let Some(path) = cgroups.lines().find_map(|l| l.strip_prefix("0::")) else {
        return Some(machine);
    };
    let root = Path::new("/sys/fs/cgroup");
    let (mut dir, mut room) = (root.join(path.trim_start_matches('/')), machine);
    loop {
        let read = |name| fs::read_to_string(dir.join(name)).ok();
        if let (Some(max), Some(cur)) = (
            read("memory.max").and_then(|s| s.trim().parse::<u64>().ok()),
            read("memory.current").and_then(|s| s.trim().parse::<u64>().ok()),
        ) {
            let inactive = read("memory.stat")
                .and_then(|s| parse(&s, "inactive_file ", ""))
                .unwrap_or(0);
            room = room.min(max.saturating_sub(cur.saturating_sub(inactive)));
        }
        if dir == root || !dir.pop() {
            return Some(room);
        }
    }
}

#[cfg(not(target_os = "linux"))]
const fn available_memory() -> Option<u64> {
    None
}
