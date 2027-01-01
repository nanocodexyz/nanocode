mod local;
mod output;
mod replay;

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    future::Future,
    sync::{
        Arc, Weak,
        atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nanocode_code_mode_engine::{CellTools, EmbeddedHost as Worker, Interrupt, RuntimeEvent};
use nanocode_platform::{Instant, elapsed, now};
use nanocode_process_contracts::MIN_POLL_YIELD_MS;
use nanocode_sync::{
    Atom, FutureExt, InOrder, Notify, Signal, Slot, StreamExt, mpsc, oneshot, watch,
};
use nanocode_tool_contracts::{CellGate, ToolProcessTraceWire, ToolReceipt};
use nanocode_trace::{Instrument, Span, field::Empty, info_span, warn};
use serde_json::{Value, json, value::RawValue};

use crate::{
    CodeModeToolObservation, CodeModeToolset, ToolContext, ToolOutput, ToolOutputBody,
    ToolOutputContent,
    code_mode_spec::{
        self as spec, COMPLETED_STATUS, EXEC_PRAGMA_PREFIX, NOTHING_YET, RUNNING_FOR,
        RUNNING_OUTPUT, RUNNING_STATUS, SILENT_SINCE_YIELD, STILL_RUNNING,
    },
    embedded::OwnedToolContext,
    sim::{Mutation, mutated},
};

pub use crate::embedded::{
    CodeModeCell, CodeModeExecution, CodeModeNotification, CodeModeObserver, CodeModeUpdate,
    NestedToolCall,
};
pub use local::LocalCells;
pub use nanocode_cell_journal::JournalEntry;
#[cfg(target_family = "wasm")]
pub use nanocode_code_mode_engine::DEFAULT_INTERRUPT_CHECKS;
pub use nanocode_code_mode_engine::{
    SnapshotStore, bytes, cell_memory, set_cell_memory, set_interrupt_checks, set_snapshot_store,
};
pub use replay::{
    CELL_JOURNAL_DROPPED, CELL_JOURNAL_VERSION, CellHold, CellJournal, CellJournalHeader,
    CellJournalSink, CellJournalState, CellJournalUpdate, CellJournals, JournaledCall,
    JournaledCallState, MovedCells, PendingRestore,
};
pub use spec::{
    exec_spec, exec_spec_budgeted, exec_spec_with, exec_spec_yielding, source_budgeted,
    source_with_options, source_yielding, wait_budgeted, wait_spec, wait_spec_with,
    wait_spec_yielding, wait_yielding,
};

use replay::{CellLife, CellRecord, CellStatus, ReplayPlan, Restored};

#[cfg(not(target_family = "wasm"))]
type CallFuture<'a> = nanocode_sync::future::BoxFuture<'a, CompletedNestedCall>;
#[cfg(target_family = "wasm")]
type CallFuture<'a> = nanocode_sync::future::LocalBoxFuture<'a, CompletedNestedCall>;
#[cfg(not(target_family = "wasm"))]
type FlushFuture = nanocode_sync::future::BoxFuture<'static, ()>;
#[cfg(target_family = "wasm")]
type FlushFuture = nanocode_sync::future::LocalBoxFuture<'static, ()>;

const OBSERVER_YIELD_GRACE: Duration = Duration::from_secs(1);
const MIN_YIELD_FOR_OBSERVER_GRACE: Duration = Duration::from_secs(10);
const CELL_RUNNING: u8 = 0;
const CELL_TERMINATING: u8 = 1;
const CELL_CLAIMED: u8 = 2;
const CELL_CLOSED: u8 = 3;
const LOGGED_PER_TOOL: u64 = 100;
const CALL_LIMIT: &str = "call_limit";
const UNRECORDED: &str = "unrecorded";
const CALL_INTERRUPTED: &str = "CODE_MODE_CALL_INTERRUPTED";
const STREAM_OUTPUT_AFTER: Duration = Duration::from_millis(500);
const STREAMED_OUTPUT_BYTES: usize = 64 * 1024;
const TERMINATED_OUTPUT_BYTES: usize = 16 * 1024;
const MAX_BOUNDED_WAIT_MS: u64 = 180_000;
const BOUNDED_GRACE_MS: u64 = 2_000;

#[cfg(not(target_family = "wasm"))]
fn spawn(future: impl Future<Output = ()> + Send + 'static) {
    nanocode_platform::spawn(future);
}

#[cfg(target_family = "wasm")]
fn spawn(future: impl Future<Output = ()> + 'static) {
    nanocode_platform::spawn_local(future);
}

async fn maybe_fut<F: Future>(fut: Option<F>) -> F::Output {
    match fut {
        Some(f) => f.await,
        None => std::future::pending().await,
    }
}

fn elapsed_ns(since: Instant) -> u64 {
    u64::try_from(elapsed(since).as_nanos()).unwrap_or(u64::MAX)
}

fn ns_between(later: Instant, earlier: Instant) -> u64 {
    u64::try_from(later.duration_since(earlier).as_nanos()).unwrap_or(u64::MAX)
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

fn record_elapsed(field: &'static str, since: Instant) {
    Span::current().record(field, elapsed_ns(since));
}

fn record_span_outcome(span: &Span, ok: bool, since: Instant) {
    span.record("status", if ok { "completed" } else { "failed" });
    span.record("otel.status_code", if ok { "OK" } else { "ERROR" });
    span.record("duration_ns", elapsed_ns(since));
}

fn with_image_reader(metadata: &[Arc<Value>]) -> Vec<Arc<Value>> {
    let mut tools = metadata.to_vec();
    if let Some((i, field)) = tools.iter().enumerate().find_map(|(i, tool)| {
        let name = tool
            .get("tool_name")
            .or_else(|| tool.get("name"))
            .and_then(Value::as_str)?;
        let field = crate::code_mode_description::image_reader(name)?;
        if tool
            .get("input_schema")
            .and_then(|s| s.get("properties")?.as_object())
            .is_some_and(|p| !p.contains_key(field))
        {
            return None;
        }
        Some((i, field))
    }) && let Some(Value::Object(fields)) = tools.get_mut(i).map(Arc::make_mut)
    {
        fields.insert("image_reader".to_owned(), Value::from(field));
    }
    tools
}

fn request_flush(
    record: Option<&Arc<CellRecord>>,
    flushing: &mut Option<FlushFuture>,
    again: &mut bool,
) {
    let Some(record) = record.filter(|r| r.persistence.is_some()) else {
        return;
    };
    if flushing.is_some() {
        *again = true;
        return;
    }
    let record = Arc::clone(record);
    *flushing = Some(Box::pin(async move { record.flush().await }));
}

async fn persist_observer(record: &Arc<CellRecord>) {
    record.register_observer();
    if mutated(Mutation::ObserverSaveHeld) {
        record.persist(Vec::new()).await;
    } else {
        record.queue_persist();
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CellGuard {
    pub calls_per_tool: u64,
    pub refused_before_stop: usize,
    pub failing_streak: usize,
    pub failing_stall: Duration,
}

#[derive(Clone, Copy)]
struct Limits {
    nested: usize,
    guard: Option<CellGuard>,
}

struct NestedCatalog {
    metadata: Arc<[Arc<Value>]>,
    encoded: Arc<CellTools>,
}

impl NestedCatalog {
    fn encodes(&self, metadata: &Arc<[Arc<Value>]>) -> bool {
        Arc::ptr_eq(&self.metadata, metadata) || *self.metadata == **metadata
    }
}

pub struct CodeModeRuntime {
    cells: Arc<Atom<CellRegistry>>,
    stored: Arc<Atom<HashMap<String, Arc<RawValue>>>>,
    host: Arc<Slot<Worker>>,
    current_turn: Arc<AtomicU64>,
    preempt: watch::Sender<(u64, u64)>,
    preempt_consumed: Arc<AtomicU64>,
    prelude: Option<Arc<str>>,
    journals: Option<CellJournals>,
    limits: Limits,
    exec_yield: Duration,
    wait_yield: Duration,
    catalog: Arc<Atom<Option<Arc<NestedCatalog>>>>,
}

#[derive(Clone)]
pub struct CodeModeControl {
    current_turn: Arc<AtomicU64>,
    preempt: watch::Sender<(u64, u64)>,
    preempt_consumed: Arc<AtomicU64>,
    cells: Arc<Atom<CellRegistry>>,
    host: Arc<Slot<Worker>>,
    catalog: Arc<Atom<Option<Arc<NestedCatalog>>>>,
}

async fn spawn_worker() -> Result<Worker, String> {
    let started = now();
    let span = info_span!(
        target: "nanocode_code_mode", "code_mode.host_spawn",
        otel.kind = "internal", otel.status_code = Empty, status = Empty, duration_ns = Empty,
    );
    let res = Worker::spawn_available().instrument(span.clone()).await;
    record_span_outcome(&span, res.is_ok(), started);
    res
}

#[derive(Clone)]
struct CellRegistry {
    next_cell_id: u64,
    live_cells: BTreeMap<u64, Arc<LiveCell>>,
    finished: BTreeMap<String, CellJournals>,
    admission_epoch: u64,
}

impl CellRegistry {
    fn admits(&self, epoch: u64) -> bool {
        self.admission_epoch == epoch || mutated(Mutation::AdmitsStale)
    }

    fn fence(&mut self) {
        self.admission_epoch = self
            .admission_epoch
            .checked_add(1)
            .expect("admission epochs fit in u64");
    }

    const fn allocate_cell_id(&mut self) -> u64 {
        let id = self.next_cell_id;
        self.next_cell_id = self.next_cell_id.saturating_add(1);
        id
    }
}

struct ObsLock {
    slot: Slot<CellObservationState>,
    notify: Notify,
}

struct ObsGuard<'a> {
    lock: &'a ObsLock,
    state: Option<CellObservationState>,
}

impl Drop for ObsGuard<'_> {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            self.lock.slot.put(state);
            self.lock.notify.notify_one();
        }
    }
}

impl ObsLock {
    fn new(state: CellObservationState) -> Self {
        Self {
            slot: Slot::new(Some(state)),
            notify: Notify::new(),
        }
    }

    async fn lock(&self) -> ObsGuard<'_> {
        loop {
            let notified = self.notify.notified();
            if let Some(state) = self.slot.take() {
                return ObsGuard {
                    lock: self,
                    state: Some(state),
                };
            }
            notified.await;
        }
    }
}

struct LiveCell {
    tools: Arc<dyn CodeModeToolset>,
    id: u64,
    origin_call_id: String,
    session_id: String,
    turn_id: AtomicU64,
    obs: Arc<ObsLock>,
    observers: Atom<Weak<()>>,
    phase: Arc<AtomicU8>,
    interrupt: Interrupt,
    terminate: Slot<oneshot::Sender<()>>,
    finished: Arc<Signal>,
    relay: Slot<(Arc<Notify>, Arc<Signal>)>,
    record: Option<Arc<CellRecord>>,
}

struct Fire(Arc<Signal>);

impl Drop for Fire {
    fn drop(&mut self) {
        self.0.fire();
    }
}

struct CellObservationState {
    updates: mpsc::UnboundedReceiver<CellUpdate>,
    replay: VecDeque<CellUpdate>,
    replayed_calls: Vec<NestedToolCall>,
    buffered: ObservationBuffer,
    receipts: Vec<Arc<dyn ToolReceipt>>,
    streamed: usize,
    streamed_bytes: usize,
    content_seen: u64,
    running: Vec<RunningCall>,
    yielded: bool,
    truncated: bool,
}

struct RunningCall {
    call_id: String,
    input: Arc<Value>,
    name: String,
    started: Instant,
}

#[derive(Default)]
struct ObservationBuffer {
    content: Vec<ToolOutputContent>,
    nested_calls: Vec<ObservedNestedCall>,
    notifications: Vec<CodeModeNotification>,
    returned: u64,
    failed: u64,
    statuses: Vec<String>,
    latest: Option<(String, String)>,
    abandoned: Vec<String>,
}

enum CellUpdate {
    Started {
        call_id: String,
        name: String,
        input: Arc<Value>,
        started: Instant,
        delivered: bool,
        logged: bool,
    },
    NestedCall(ObservedNestedCall),
    Notification {
        notification: CodeModeNotification,
        delivered: bool,
        buffered: bool,
    },
    Content(ToolOutputContent),
    Yielded,
    Replayed(Vec<NestedToolCall>),
    Completed,
    Terminated,
    ScriptFailed(String),
    HostFailed(String),
}

struct NoopObserver;

impl CodeModeObserver for NoopObserver {
    fn update(&mut self, _: CodeModeUpdate<'_>) {}
}

struct CompletedNestedCall {
    id: u64,
    input: Arc<Value>,
    call: NestedToolCall,
    process_trace: Option<ToolProcessTraceWire>,
    receipts: Vec<Arc<dyn ToolReceipt>>,
    encoded: Option<String>,
}

struct ObservedNestedCall {
    id: u64,
    call: NestedToolCall,
    process_trace: Option<ToolProcessTraceWire>,
    delivered: bool,
    logged: bool,
    receipts: Vec<Arc<dyn ToolReceipt>>,
}

struct PendingCall {
    call_id: String,
    name: String,
    input: Arc<Value>,
    started: Instant,
    started_after_ns: u64,
    logged: bool,
}

struct UnloggedCalls {
    parent_call_id: String,
    counts: HashMap<String, u64>,
    updates: mpsc::UnboundedSender<CellUpdate>,
}

impl Drop for UnloggedCalls {
    fn drop(&mut self) {
        let mut counts: Vec<_> = self
            .counts
            .drain()
            .filter(|(_, c)| *c > LOGGED_PER_TOOL)
            .collect();
        counts.sort();
        for (name, count) in counts {
            let text = format!(
                "{} more {name} calls in this cell ran without being logged one by one",
                count - LOGGED_PER_TOOL
            );
            let _ = self.updates.send(CellUpdate::Notification {
                notification: CodeModeNotification::new(&self.parent_call_id, text),
                delivered: false,
                buffered: false,
            });
        }
    }
}

struct CellWatch {
    guard: Option<CellGuard>,
    refused: usize,
    streak: Option<(String, String, usize)>,
    failed: BTreeMap<(String, String), usize>,
    succeeded: usize,
    noted: bool,
    stall: Option<Instant>,
}

enum Watched {
    Quiet,
    Note(String),
    Stop(String),
}

impl CellWatch {
    const fn new(guard: Option<CellGuard>) -> Self {
        Self {
            guard,
            refused: 0,
            streak: None,
            failed: BTreeMap::new(),
            succeeded: 0,
            noted: false,
            stall: None,
        }
    }

    fn settled(&mut self, call: &NestedToolCall, at: Instant) -> Watched {
        let Some(guard) = self.guard else {
            return Watched::Quiet;
        };
        let value = &call.structured_result;
        if call.success && value.get("isError") != Some(&Value::Bool(true)) {
            self.succeeded += 1;
            self.streak = None;
            if self.noted {
                self.stall = at.checked_add(guard.failing_stall);
            }
            return Watched::Quiet;
        }
        let code = value
            .get("code")
            .and_then(Value::as_str)
            .filter(|c| {
                !c.is_empty()
                    && c.len() <= 40
                    && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            })
            .unwrap_or("failed");
        *self
            .failed
            .entry((call.name.clone(), code.to_owned()))
            .or_default() += 1;
        if code == CALL_LIMIT {
            self.refused += 1;
            if self.refused >= guard.refused_before_stop {
                return Watched::Stop(format!(
                    "This cell called {} more than {} times and kept calling after {} calls were refused, so it was stopped. Batch the work into fewer calls or split it across cells.",
                    call.name, guard.calls_per_tool, guard.refused_before_stop
                ));
            }
        }
        let retryable = value.get("retryable").and_then(Value::as_bool) == Some(true);
        self.streak = match self.streak.take() {
            _ if retryable => None,
            Some((s, _, n)) if s == code => Some((s, call.name.clone(), n + 1)),
            _ => Some((code.to_owned(), call.name.clone(), 1)),
        };
        let Some((code, tool, streak)) = &self.streak else {
            return Watched::Quiet;
        };
        if *streak < guard.failing_streak || self.noted {
            return Watched::Quiet;
        }
        self.noted = true;
        self.stall = at.checked_add(guard.failing_stall);
        let failed = self
            .failed
            .iter()
            .map(|((t, c), n)| format!("{t} {c} ×{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        Watched::Note(format!(
            "This cell is still running, but its latest {streak} nested calls all failed with `{code}` (the last one {tool}), and calling again won't fix that. Its failed calls so far: {failed}. {} succeeded. Its later calls will most likely fail the same way. End it with `wait` and `terminate: true`, read the error, and change course: don't start the same calls again. If it runs on for {} seconds without a call succeeding, it is stopped.",
            self.succeeded,
            guard.failing_stall.as_secs()
        ))
    }

    fn stalled(&self) -> String {
        let stall = self.guard.map_or(0, |g| g.failing_stall.as_secs());
        format!(
            "This cell ran {stall} seconds after its nested calls kept failing without one succeeding, so it was stopped."
        )
    }
}

#[derive(Clone, Copy)]
enum Nested {
    Run,
    Recover,
    Refuse(u64),
}

struct PendingCallReceipts {
    calls: BTreeMap<u64, PendingCall>,
    updates: mpsc::UnboundedSender<CellUpdate>,
}

impl Drop for PendingCallReceipts {
    fn drop(&mut self) {
        let message = "Code Mode cell ended before the tool returned; execution outcome unknown";
        for (id, p) in std::mem::take(&mut self.calls) {
            let call = NestedToolCall {
                call_id: p.call_id,
                name: p.name,
                input: Arc::unwrap_or_clone(p.input),
                output: ToolOutputBody::Text(message.to_owned()),
                structured_result: json!({
                    "error": message, "code": CALL_INTERRUPTED, "outcome": "unknown",
                }),
                success: false,
                started_after_ns: p.started_after_ns,
                duration_ns: elapsed_ns(p.started),
                metadata: None,
                settled_after_script: true,
            };
            let _ = self
                .updates
                .send(CellUpdate::NestedCall(ObservedNestedCall {
                    id,
                    call,
                    process_trace: None,
                    delivered: false,
                    logged: p.logged,
                    receipts: Vec::new(),
                }));
        }
    }
}

enum CellTerminal {
    Completed(HashMap<String, Arc<RawValue>>),
    ScriptFailed(String, HashMap<String, Arc<RawValue>>),
    Terminated(HashMap<String, Arc<RawValue>>),
    Diverged(String),
    Stopped(String),
}

struct CellLaunch {
    id: u64,
    turn_id: u64,
    source: String,
    tools: Arc<dyn CodeModeToolset>,
    catalog: Arc<CellTools>,
    context: OwnedToolContext,
    stored: HashMap<String, Arc<RawValue>>,
    shared_stored: Arc<Atom<HashMap<String, Arc<RawValue>>>>,
    host: Arc<Slot<Worker>>,
    prelude: Option<Arc<str>>,
    limits: Limits,
    journaling: Option<(Arc<CellRecord>, Option<ReplayPlan>)>,
}

impl CodeModeRuntime {
    pub fn new_with_turn(current_turn: Arc<AtomicU64>) -> Self {
        Self {
            cells: Arc::new(Atom::new(CellRegistry {
                next_cell_id: 1,
                live_cells: BTreeMap::new(),
                finished: BTreeMap::new(),
                admission_epoch: 0,
            })),
            stored: Arc::default(),
            host: Arc::default(),
            current_turn,
            preempt: watch::channel((0, 0)).0,
            preempt_consumed: Arc::new(AtomicU64::new(0)),
            prelude: None,
            journals: None,
            limits: Limits {
                nested: usize::MAX,
                guard: None,
            },
            exec_yield: spec::DEFAULT_YIELD,
            wait_yield: spec::DEFAULT_YIELD,
            catalog: Arc::default(),
        }
    }

    fn preemption(&self) -> Preemption {
        Preemption {
            signal: self.preempt.subscribe(),
            turn: self.current_turn.load(Ordering::Acquire),
            seen: self.preempt_consumed.load(Ordering::Acquire),
            consumed: Arc::clone(&self.preempt_consumed),
        }
    }

    fn cell_tools(&self, metadata: &Arc<[Arc<Value>]>) -> Result<Arc<CellTools>, String> {
        static LIVE: std::sync::LazyLock<Atom<Vec<Weak<NestedCatalog>>>> =
            std::sync::LazyLock::new(Atom::default);
        if let Some(encoded) = self.catalog.read(|c| {
            c.as_ref()
                .filter(|c| c.encodes(metadata))
                .map(|c| Arc::clone(&c.encoded))
        }) {
            return Ok(encoded);
        }
        let catalog = match LIVE.read(|live| {
            live.iter()
                .filter_map(Weak::upgrade)
                .find(|c| c.encodes(metadata))
        }) {
            Some(c) => c,
            None => {
                let c = Arc::new(NestedCatalog {
                    metadata: Arc::clone(metadata),
                    encoded: Arc::new(CellTools::shared(with_image_reader(metadata).into())?),
                });
                let weak = Arc::downgrade(&c);
                LIVE.update(|live| {
                    live.retain(|w| w.strong_count() > 0);
                    live.push(Weak::clone(&weak));
                });
                c
            }
        };
        let encoded = Arc::clone(&catalog.encoded);
        self.catalog.set(Some(catalog));
        Ok(encoded)
    }

    pub const fn set_nested_call_limit(&mut self, limit: usize) {
        self.limits.nested = limit;
    }

    pub const fn set_cell_guard(&mut self, guard: CellGuard) {
        self.limits.guard = Some(guard);
    }

    pub const fn set_default_yield(&mut self, after: Duration) {
        self.exec_yield = after;
        self.wait_yield = after;
    }

    pub const fn set_exec_yield(&mut self, after: Duration) {
        self.exec_yield = after;
    }

    #[must_use]
    pub fn with_journals(mut self, journals: CellJournals) -> Self {
        self.journals = Some(journals);
        self
    }

    fn with_stored(mut self, stored: Arc<Atom<HashMap<String, Arc<RawValue>>>>) -> Self {
        self.stored = stored;
        self
    }

    pub fn set_journals(&mut self, journals: CellJournals) {
        self.journals = Some(journals);
    }

    #[must_use]
    pub const fn journals(&self) -> Option<&CellJournals> {
        self.journals.as_ref()
    }

    #[must_use]
    pub fn with_prelude(mut self, prelude: impl Into<Arc<str>>) -> Self {
        self.prelude = Some(prelude.into());
        self
    }

    #[must_use]
    pub fn quiet(&self) -> bool {
        self.cells.read(|r| r.live_cells.is_empty())
    }

    pub fn control(&self) -> CodeModeControl {
        CodeModeControl {
            current_turn: Arc::clone(&self.current_turn),
            preempt: self.preempt.clone(),
            preempt_consumed: Arc::clone(&self.preempt_consumed),
            cells: Arc::clone(&self.cells),
            host: Arc::clone(&self.host),
            catalog: Arc::clone(&self.catalog),
        }
    }

    pub async fn adopt(&self, tools: Arc<dyn CodeModeToolset>, context: &OwnedToolContext) {
        let Some(journals) = &self.journals else {
            return;
        };
        journals.load(&context.session_id).await;
        journals.await_restore(&context.session_id).await;
        self.restore_stored(journals, &context.session_id);
        if !journals.has_restored(&context.session_id) {
            return;
        }
        let epoch = self.cells.read(|r| r.admission_epoch);
        let Some(restored) = journals.take_restored(&context.session_id).map(Arc::new) else {
            return;
        };
        let turn = self.current_turn.load(Ordering::Acquire);
        let mut refused = Vec::new();
        for journal in restored.cells.iter().cloned() {
            let ours = journal.session_id == context.session_id;
            if ours && journal.is_dropped() && !mutated(Mutation::DroppedKept) {
                self.bump_cell_id(journal.cell_id);
                retired(&self.cells, &journal.session_id, journals);
                journals.retire_dropped(&journal);
                continue;
            }
            if journal.version != CELL_JOURNAL_VERSION || !ours {
                warn!(
                    target: "nanocode_code_mode", cell_id = journal.cell_id,
                    version = journal.version,
                    "skipped a Code Mode cell journal this runtime cannot replay"
                );
                continue;
            }
            if journal.finished {
                self.bump_cell_id(journal.cell_id);
                journals.keep_dormant(journal, &restored);
                continue;
            }
            if let Some(Err(cell)) =
                self.revive(&tools, context, journals, journal, &restored, turn, epoch)
            {
                refused.push(cell);
            }
        }
        for cell in refused {
            cell.join().await;
        }
    }

    fn bump_cell_id(&self, cell_id: u64) {
        self.cells
            .update(|r| r.next_cell_id = r.next_cell_id.max(cell_id.saturating_add(1)));
    }

    fn restore_stored(&self, journals: &CellJournals, session_id: &str) {
        let Some(restored) = journals.take_stored(session_id) else {
            return;
        };
        self.stored.update(|stored| {
            for (k, v) in &restored {
                stored.entry(k.clone()).or_insert_with(|| Arc::clone(v));
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn revive(
        &self,
        tools: &Arc<dyn CodeModeToolset>,
        context: &OwnedToolContext,
        journals: &CellJournals,
        journal: CellJournal,
        restored: &Restored,
        turn: u64,
        epoch: u64,
    ) -> Option<Result<Arc<LiveCell>, Arc<LiveCell>>> {
        if journal.is_dropped() {
            return None;
        }
        let cell_id = journal.cell_id;
        let cell_context = OwnedToolContext {
            call_id: journal.origin_call_id.clone(),
            output_token_budget: journal
                .max_output_tokens
                .unwrap_or(context.output_token_budget),
            cell_gate: None,
            deferred_output: false,
            ..context.clone()
        };
        let stored = journal.stored_values();
        let metadata = crate::toolset::shared_tool_metadata(journal.tools.iter().cloned());
        let catalog = match self.cell_tools(&metadata) {
            Ok(c) => c,
            Err(error) => {
                warn!(
                    target: "nanocode_code_mode", cell_id, %error,
                    "skipped a Code Mode cell journal whose tools cannot be encoded"
                );
                return None;
            }
        };
        let record = Arc::new(CellRecord {
            cell_id,
            session_id: journal.session_id.clone(),
            origin_call_id: journal.origin_call_id.clone(),
            script: journal.script.clone(),
            tools: metadata,
            stored: stored.clone(),
            started_at_ms: journal.started_at_ms,
            prelude: journal.prelude,
            yield_time_ms: journal.yield_time_ms,
            max_output_tokens: journal.max_output_tokens,
            journal: nanocode_code_mode_engine::SharedJournal::new(),
            status: Atom::new(CellStatus {
                observer_call_id: journal.observer_call_id.clone(),
                observer_yield_ms: journal.observer_yield_ms,
                observer_since_ms: journal.observer_since_ms,
                content_returned: journal.content_returned,
                ..CellStatus::new(CellLife::started(true))
            }),
            hold: watch::channel(journals.holding(&journal.session_id)).0,
            persistence: journals.restored_persistence(journal.finished),
            gate: None,
        });
        journals.register(&record);
        let completed = if journal.finished
            && journal.origin_call_id == context.call_id
            && !mutated(Mutation::DropReplayedCalls)
        {
            completed_calls(&journal)
        } else {
            Vec::new()
        };
        let plan = ReplayPlan {
            completed,
            entries: journal.entries,
            calls: journal.calls,
            fallback: restored.fallback.clone(),
            outcomes: restored.outcomes.clone(),
            content_returned: journal.content_returned,
        };
        let cell = Arc::new(LiveCell::spawn(CellLaunch {
            id: cell_id,
            turn_id: turn,
            source: journal.script,
            tools: Arc::clone(tools),
            catalog,
            context: cell_context,
            stored,
            shared_stored: Arc::clone(&self.stored),
            host: Arc::clone(&self.host),
            prelude: self.prelude.clone(),
            limits: self.limits,
            journaling: Some((record, Some(plan))),
        }));
        let admitted = self.cells.update(|r| {
            r.next_cell_id = r.next_cell_id.max(cell_id.saturating_add(1));
            let ok = r.admits(epoch);
            if ok {
                r.live_cells.insert(cell_id, Arc::clone(&cell));
            }
            ok
        });
        if !admitted {
            retire_cell(&self.cells, &cell);
            cell.request_terminate();
            return Some(Err(cell));
        }
        cell.yielded();
        Some(Ok(cell))
    }

    fn find_recorded_cell(&self, call_id: &str) -> Option<Arc<LiveCell>> {
        self.cells.read(|r| {
            r.live_cells
                .values()
                .find(|c| {
                    c.record.as_ref().is_some_and(|rec| {
                        rec.origin_call_id == call_id
                            || rec.status(|s| s.observer_call_id.as_deref() == Some(call_id))
                    })
                })
                .cloned()
        })
    }

    #[must_use]
    pub fn never_recorded(&self, session_id: &str, call_id: &str) -> bool {
        self.journals
            .as_ref()
            .is_some_and(|j| j.never_recorded(session_id, call_id))
            && self.find_recorded_cell(call_id).is_none()
    }

    async fn finish_observation(
        &self,
        cell: &Arc<LiveCell>,
        mut execution: CodeModeExecution,
        running: bool,
        secure: bool,
    ) -> CodeModeExecution {
        if running {
            if secure {
                cell.yielded();
                if let Some(record) = &cell.record {
                    record.secure().await;
                }
            }
        } else {
            self.remove_and_join(cell).await;
        }
        execution.cell = Some(CodeModeCell {
            origin_call_id: cell.origin_call_id.clone(),
            running,
        });
        execution
    }

    pub async fn recover_with_updates(
        &self,
        tools: Arc<dyn CodeModeToolset>,
        context: OwnedToolContext,
        observer: &mut dyn CodeModeObserver,
    ) -> Option<CodeModeExecution> {
        let started_at = now();
        self.adopt(Arc::clone(&tools), &context).await;
        let call_id = context.call_id.as_str();
        let cell = match self.find_recorded_cell(call_id) {
            Some(c) => c,
            None => {
                let journals = self.journals.as_ref()?;
                let (journal, restored) = journals.take_dormant(&context.session_id, call_id)?;
                let journal = journals.whole(journal).await?;
                let epoch = self.cells.read(|r| r.admission_epoch);
                let turn = self.current_turn.load(Ordering::Acquire);
                match self.revive(&tools, &context, journals, journal, &restored, turn, epoch)? {
                    Ok(c) => c,
                    Err(c) => {
                        c.join().await;
                        return None;
                    }
                }
            }
        };
        let record = cell.record.clone()?;
        let claim = cell.begin_observation().await?;
        let (yield_ms, persisted_since) = record.update(|s| {
            let obs_yield = s
                .observer_yield_ms
                .filter(|_| s.observer_call_id.as_deref() == Some(call_id));
            let persisted = s
                .observer_since_ms
                .filter(|_| match s.observer_call_id.as_deref() {
                    Some(obs) => obs == call_id,
                    None => record.origin_call_id == call_id,
                })
                .or_else(|| {
                    (record.origin_call_id == call_id)
                        .then_some(record.started_at_ms)
                        .flatten()
                });
            let since = persisted.unwrap_or_else(replay::wall_ms);
            s.observer_call_id = Some(call_id.to_owned());
            s.observer_yield_ms = obs_yield;
            s.observer_since_ms = Some(since);
            (
                obs_yield
                    .unwrap_or(record.yield_time_ms)
                    .saturating_sub(replay::wall_ms().saturating_sub(since)),
                persisted,
            )
        });
        persist_observer(&record).await;
        cell.turn_id
            .store(self.current_turn.load(Ordering::Acquire), Ordering::Release);
        cell.tools.cell_observed(&cell.origin_call_id, true);
        let preempt = self
            .journals
            .as_ref()
            .is_some_and(|j| j.preempts_recovery(&context.session_id))
            .then(|| self.preemption());
        let start = match persisted_since {
            Some(ms) if !mutated(Mutation::ReplayWallTimeResets) => ObservationStart::WallMs(ms),
            _ => ObservationStart::Instant(started_at),
        };
        let y = observer_yield_timeout(Duration::from_millis(yield_ms));
        let (execution, running) = cell
            .observe(
                claim,
                start,
                ObservationMode::YieldAfter(y, y, preempt, false),
                record.max_output_tokens,
                Some((call_id, context.turn_id.as_deref())),
                observer,
            )
            .await;
        Some(
            self.finish_observation(&cell, execution, running, true)
                .await,
        )
    }

    pub async fn execute(
        &self,
        source: &str,
        tools: Arc<dyn CodeModeToolset>,
        context: OwnedToolContext,
    ) -> CodeModeExecution {
        self.execute_with_updates(source, tools, context, &mut NoopObserver)
            .await
    }

    pub async fn execute_with_updates(
        &self,
        source: &str,
        tools: Arc<dyn CodeModeToolset>,
        context: OwnedToolContext,
        observer: &mut dyn CodeModeObserver,
    ) -> CodeModeExecution {
        let started = now();
        let span = info_span!(
            target: "nanocode_code_mode", "code_mode.cell",
            otel.kind = "internal", otel.status_code = Empty,
            session.id = context.session_id.as_str(), tool.call_id = context.call_id.as_str(),
            cell.id = Empty, source.bytes = source.len(), source.lines = source.lines().count(),
            output.max_tokens = Empty, nested.count = Empty, nested.busy_ns = Empty,
            nested.max_concurrent = Empty, running = Empty, status = Empty, duration_ns = Empty,
        );
        let execution = self
            .execute_inner(source, tools, context, started, observer)
            .instrument(span.clone())
            .await;
        span.record("nested.count", execution.nested_calls.len());
        finish_cell_span(&span, &execution, started);
        execution
    }

    async fn execute_inner(
        &self,
        source: &str,
        tools: Arc<dyn CodeModeToolset>,
        context: OwnedToolContext,
        started_at: Instant,
        observer: &mut dyn CodeModeObserver,
    ) -> CodeModeExecution {
        let preempt = self.preemption();
        let epoch = self.cells.read(|r| r.admission_epoch);
        let source = match parse_exec_source(source) {
            Ok(s) => s,
            Err(m) => return failed_execution(started_at, &m),
        };
        let budget = source
            .max_output_tokens
            .unwrap_or(crate::contract::DEFAULT_TOOL_OUTPUT_TOKENS);
        Span::current().record("output.max_tokens", budget);
        let context = context.with_output_token_budget(budget);
        let turn_id = context.turn_id.clone();

        let held = crate::sim::hold_admission();
        if let Some(j) = &self.journals {
            j.load(&context.session_id).await;
            j.await_restore(&context.session_id).await;
        }
        crate::sim::release_admission(held);
        if !self.cells.read(|r| r.admits(epoch)) {
            return terminated_execution(tools.as_ref(), started_at, budget);
        }
        if let Some(j) = &self.journals {
            self.restore_stored(j, &context.session_id);
            j.discard_restored(&context.session_id).await;
            j.release_finished(&context.session_id).await;
        }
        let yield_ms = source.yield_time_ms;
        let cell = match self
            .admit(source, tools, context, (epoch, started_at))
            .await
        {
            Ok(c) => c,
            Err(refused) => return refused,
        };
        let claim = cell.claim();
        let y = observer_yield_timeout(yield_ms.map_or(self.exec_yield, Duration::from_millis));
        let (execution, running) = cell
            .observe(
                claim,
                ObservationStart::Instant(started_at),
                ObservationMode::Started(y, preempt, yield_ms.is_none()),
                Some(budget),
                Some((&cell.origin_call_id, turn_id.as_deref())),
                observer,
            )
            .await;
        Span::current().record("running", running);
        self.finish_observation(&cell, execution, running, true)
            .await
    }

    async fn admit(
        &self,
        source: ParsedExecSource,
        tools: Arc<dyn CodeModeToolset>,
        context: OwnedToolContext,
        (epoch, started_at): (u64, Instant),
    ) -> Result<Arc<LiveCell>, CodeModeExecution> {
        let budget = context.output_token_budget;
        let stored = HashMap::clone(&self.stored.get());
        let metadata = tools.shared_nested_tool_metadata();
        let catalog = self
            .cell_tools(&metadata)
            .map_err(|m| failed_execution(started_at, &m))?;
        let cell_id = self.allocate_cell_id(&context.session_id);
        Span::current().record("cell.id", cell_id);
        let record = self.journals.as_ref().map(|j| {
            let now_ms = replay::wall_ms();
            let rec = Arc::new(CellRecord {
                cell_id,
                session_id: context.session_id.clone(),
                origin_call_id: context.call_id.clone(),
                script: source.code.clone(),
                tools: metadata,
                stored: stored.clone(),
                started_at_ms: Some(now_ms),
                prelude: self.prelude.is_some(),
                yield_time_ms: source.yield_time_ms.unwrap_or(millis(self.exec_yield)),
                max_output_tokens: Some(budget),
                journal: nanocode_code_mode_engine::SharedJournal::new(),
                status: Atom::new(CellStatus {
                    observer_since_ms: Some(now_ms),
                    ..CellStatus::new(CellLife::started(false))
                }),
                hold: watch::channel(j.holding(&context.session_id)).0,
                persistence: j.persistence(),
                gate: context.cell_gate.clone(),
            });
            j.register(&rec);
            rec
        });
        if !self.cells.read(|r| r.admits(epoch)) {
            return Err(terminated_execution(tools.as_ref(), started_at, budget));
        }
        let cell = Arc::new(LiveCell::spawn(CellLaunch {
            id: cell_id,
            turn_id: self.current_turn.load(Ordering::Acquire),
            source: source.code,
            tools,
            catalog,
            context,
            stored,
            shared_stored: Arc::clone(&self.stored),
            host: Arc::clone(&self.host),
            prelude: self.prelude.clone(),
            limits: self.limits,
            journaling: record.map(|r| (r, None)),
        }));
        let admitted = self.cells.update(|r| {
            let ok = r.admits(epoch);
            if ok {
                r.live_cells.insert(cell_id, Arc::clone(&cell));
            }
            ok
        });
        if !admitted {
            retire_cell(&self.cells, &cell);
            cell.request_terminate();
            cell.join().await;
            return Err(terminated_execution(
                cell.tools.as_ref(),
                started_at,
                budget,
            ));
        }
        Ok(cell)
    }

    fn allocate_cell_id(&self, session_id: &str) -> u64 {
        let Some(journals) = self
            .journals
            .as_ref()
            .filter(|_| !mutated(Mutation::CancelReusesCellId))
        else {
            return self.cells.update(CellRegistry::allocate_cell_id);
        };
        loop {
            let floor = self.cells.read(|r| r.next_cell_id);
            let id = journals.reserve_cell_id(session_id, floor);
            if self.cells.update(|r| {
                let ok = r.next_cell_id <= id;
                if ok {
                    r.next_cell_id = id.saturating_add(1);
                }
                ok
            }) {
                return id;
            }
        }
    }

    pub async fn wait(&self, input: &str, context: ToolContext<'_>) -> CodeModeExecution {
        self.wait_with_updates(input, context, &mut NoopObserver)
            .await
    }

    pub async fn wait_with_updates(
        &self,
        input: &str,
        context: ToolContext<'_>,
        observer: &mut dyn CodeModeObserver,
    ) -> CodeModeExecution {
        let started = now();
        let span = info_span!(
            target: "nanocode_code_mode", "code_mode.wait",
            otel.kind = "internal", otel.status_code = Empty,
            session.id = Empty, tool.call_id = Empty, cell.id = Empty,
            wait.yield_time_ms = Empty, wait.terminate = Empty,
            nested.busy_ns = Empty, nested.max_concurrent = Empty,
            running = Empty, status = Empty, duration_ns = Empty,
        );
        let execution = self
            .wait_inner(input, context, observer, started)
            .instrument(span.clone())
            .await;
        if let Some(cell) = &execution.cell {
            span.record("running", cell.running);
        }
        finish_cell_span(&span, &execution, started);
        execution
    }

    async fn wait_inner(
        &self,
        input: &str,
        context: ToolContext<'_>,
        observer: &mut dyn CodeModeObserver,
        started_at: Instant,
    ) -> CodeModeExecution {
        let call_id = context.call_id();
        let preempt = self.preemption();
        let (args, cell_id) = match spec::wait_arguments(input) {
            Ok(p) => p,
            Err(m) => return failed_execution(started_at, &m),
        };
        let span = Span::current();
        span.record("cell.id", cell_id);
        span.record("wait.terminate", args.terminate);
        let yield_ms = args.yield_time_ms.unwrap_or(millis(self.wait_yield));
        span.record("wait.yield_time_ms", yield_ms);
        let Some(cell) = self.cells.read(|r| r.live_cells.get(&cell_id).cloned()) else {
            return failed_execution(
                started_at,
                &format!(
                    "exec cell {cell_id} not found (`wait` only resumes a yielded `exec` cell from `Script running with cell ID ...`; for a running shell or job `session_id`, call `tools.write_stdin` or `tools.job_wait` inside `exec`)"
                ),
            );
        };
        span.record("session.id", cell.session_id.as_str());
        span.record("tool.call_id", cell.origin_call_id.as_str());
        cell.turn_id
            .store(self.current_turn.load(Ordering::Acquire), Ordering::Release);
        let Some(claim) = cell.begin_observation().await else {
            return failed_execution(
                started_at,
                &format!("exec cell {cell_id} already has an active observer"),
            );
        };
        cell.tools.cell_observed(&cell.origin_call_id, true);
        if let Some(record) = &cell.record {
            record.update(|s| {
                s.observer_call_id = Some(call_id.to_owned());
                s.observer_yield_ms = Some(yield_ms);
                s.observer_since_ms = Some(replay::wall_ms());
            });
            persist_observer(record).await;
        }
        let mode = if args.terminate {
            cell.request_terminate();
            ObservationMode::Terminate
        } else {
            let y = observer_yield_timeout(Duration::from_millis(yield_ms));
            let quiet = y.max(Duration::from_millis(MIN_POLL_YIELD_MS));
            ObservationMode::YieldAfter(y, quiet, Some(preempt), args.yield_time_ms.is_none())
        };
        let (execution, running) = cell
            .observe(
                claim,
                ObservationStart::Instant(started_at),
                mode,
                args.max_tokens,
                Some((call_id, context.turn_id())),
                observer,
            )
            .await;
        self.finish_observation(&cell, execution, running, !args.terminate)
            .await
    }

    async fn remove_and_join(&self, cell: &Arc<LiveCell>) {
        let journals = match (&self.journals, &cell.record) {
            (Some(j), Some(r)) => {
                j.finished(r).await;
                Some(j)
            }
            _ => {
                cell.retire();
                None
            }
        };
        self.cells.update(|r| {
            if let Some(j) = journals {
                r.finished
                    .entry(cell.session_id.clone())
                    .or_insert_with(|| j.clone());
            }
            if r.live_cells
                .get(&cell.id)
                .is_some_and(|reg| Arc::ptr_eq(reg, cell))
            {
                r.live_cells.remove(&cell.id);
            }
        });
        cell.join().await;
    }
}

fn retired(cells: &Atom<CellRegistry>, session_id: &str, journals: &CellJournals) {
    cells.update(|r| {
        r.finished
            .entry(session_id.to_owned())
            .or_insert_with(|| journals.clone());
    });
}

fn retire_cell(cells: &Atom<CellRegistry>, cell: &LiveCell) {
    if let Some(j) = cell.retire() {
        retired(cells, &cell.session_id, &j);
    }
}

fn completed_calls(journal: &CellJournal) -> Vec<NestedToolCall> {
    let (mut counts, mut pending, mut completed) =
        (HashMap::new(), HashMap::new(), BTreeMap::new());
    for entry in &journal.entries {
        match entry {
            JournalEntry::Call {
                id, name, input, ..
            } => {
                let count = counts.entry(name).or_insert(0_u64);
                *count += 1;
                if *count <= LOGGED_PER_TOOL {
                    pending.insert(*id, (name, input));
                }
            }
            JournalEntry::Result {
                id,
                encoded,
                success,
            } => {
                if let Some((name, input)) = pending.remove(id)
                    && let Ok(result) = serde_json::from_str(encoded)
                {
                    let output = serde_json::from_str(encoded)
                        .unwrap_or_else(|_| ToolOutputBody::Text(encoded.clone()));
                    completed.insert(
                        *id,
                        NestedToolCall {
                            call_id: format!("{}/code-{id}", journal.origin_call_id),
                            name: name.clone(),
                            input: input.clone(),
                            output,
                            structured_result: result,
                            success: *success,
                            started_after_ns: 0,
                            duration_ns: 0,
                            metadata: None,
                            settled_after_script: false,
                        },
                    );
                }
            }
            _ => {}
        }
    }
    completed.into_values().collect()
}

fn finish_cell_span(span: &Span, execution: &CodeModeExecution, started: Instant) {
    record_span_outcome(span, execution.success, started);
    let (busy_ns, max_concurrent) = nested_overlap(&execution.nested_calls);
    span.record("nested.busy_ns", busy_ns);
    span.record("nested.max_concurrent", max_concurrent);
}

pub(crate) fn nested_overlap(calls: &[NestedToolCall]) -> (u64, u64) {
    let ends_first = mutated(Mutation::NestedEndsFirst);
    let starts_first = mutated(Mutation::NestedStartsFirst);
    let mut edges: Vec<(u64, u8)> = calls
        .iter()
        .flat_map(|c| {
            let end = c.started_after_ns.saturating_add(c.duration_ns);
            let end_kind = if ends_first {
                0
            } else if end == c.started_after_ns || starts_first {
                2
            } else {
                0
            };
            [(c.started_after_ns, 1), (end, end_kind)]
        })
        .collect();
    edges.sort_unstable();
    let (mut running, mut max_c, mut busy_ns, mut busy_since) = (0_u64, 0, 0, 0);
    for (at, kind) in edges {
        if kind == 1 {
            if running == 0 {
                busy_since = at;
            }
            running += 1;
            max_c = max_c.max(running);
        } else {
            running -= 1;
            if running == 0 {
                busy_ns += at - busy_since;
            }
        }
    }
    (busy_ns, max_c)
}

fn observer_yield_timeout(yield_time: Duration) -> Duration {
    if yield_time >= MIN_YIELD_FOR_OBSERVER_GRACE {
        yield_time.saturating_add(OBSERVER_YIELD_GRACE)
    } else {
        yield_time
    }
}

impl CodeModeControl {
    #[must_use]
    pub fn quiet(&self) -> bool {
        self.cells.read(|r| r.live_cells.is_empty())
    }

    pub fn preempt_turn(&self) {
        let turn = self.current_turn.load(Ordering::Acquire);
        self.preempt
            .send_modify(|g| *g = (turn, g.1.wrapping_add(1)));
    }

    pub fn settle_preempt(&self) {
        self.preempt_consumed
            .store(self.preempt.borrow().1, Ordering::Release);
    }

    pub fn begin_turn(&self) {
        if !mutated(Mutation::TurnKeepsCatalog) {
            self.catalog.set(None);
        }
        for (sid, j) in self.cells.update(|r| std::mem::take(&mut r.finished)) {
            spawn(j.forget_finished(&sid));
        }
    }

    pub async fn detach_turn(
        &self,
        turn_id: u64,
        sink: &mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send),
    ) {
        let cells: Vec<_> = self.cells.read(|r| {
            r.live_cells
                .values()
                .filter(|c| c.turn_id.load(Ordering::Acquire) == turn_id)
                .cloned()
                .collect()
        });
        for cell in cells {
            cell.detach(sink(&cell.origin_call_id));
        }
    }

    async fn stop_cells(
        &self,
        cells: Vec<Arc<LiveCell>>,
        mut observer: Option<&mut dyn CodeModeObserver>,
    ) {
        for cell in &cells {
            retire_cell(&self.cells, cell);
            cell.request_terminate();
        }
        for cell in cells {
            match observer.as_mut() {
                Some(obs) => cell.join_and_observe(*obs).await,
                None => cell.join().await,
            }
        }
    }

    pub async fn terminate_turn(&self, turn_id: u64, observer: Option<&mut dyn CodeModeObserver>) {
        crate::sim::admission_released().await;
        let cells = self.cells.update(|r| {
            r.fence();
            let ids: Vec<_> = r
                .live_cells
                .iter()
                .filter_map(|(id, c)| (c.turn_id.load(Ordering::Acquire) == turn_id).then_some(*id))
                .collect();
            ids.into_iter()
                .filter_map(|id| r.live_cells.remove(&id))
                .collect()
        });
        self.stop_cells(cells, observer).await;
    }

    pub async fn terminate_all(&self, observer: Option<&mut dyn CodeModeObserver>) {
        let cells: Vec<_> = self
            .cells
            .update(|r| {
                r.fence();
                std::mem::take(&mut r.live_cells)
            })
            .into_values()
            .collect();
        self.stop_cells(cells, observer).await;
        if let Some(mut worker) = self.host.take() {
            worker.terminate().await;
        }
    }
}

struct ParsedExecSource {
    code: String,
    yield_time_ms: Option<u64>,
    max_output_tokens: Option<usize>,
}

fn parse_exec_source(input: &str) -> Result<ParsedExecSource, String> {
    if input.trim().is_empty() {
        return Err(
            "exec expects raw JavaScript source text (non-empty). Provide JS only, optionally with first-line `// @exec: {\"yield_time_ms\": 10000, \"max_output_tokens\": 1000}`."
                .to_owned(),
        );
    }
    if let Some(key) = spec::json_wrapper_key(input) {
        return Err(format!(
            "exec expects raw JavaScript source text, but this input is a JSON object that wraps it (`{{\"{key}\": …}}`), so nothing ran. Send the JavaScript itself as the tool input. If this call's arguments are a JSON object, the source is the value of one JSON string in it and the arguments must parse: write every double quote of the source as `\\\"` and every backslash as `\\\\`, and end the object after that string."
        ));
    }
    let (first, rest) = input.split_once('\n').unwrap_or((input, ""));
    let Some(pragma) = first.trim_start().strip_prefix(EXEC_PRAGMA_PREFIX) else {
        return Ok(ParsedExecSource {
            code: input.to_owned(),
            yield_time_ms: None,
            max_output_tokens: None,
        });
    };
    if rest.trim().is_empty() {
        return Err("exec pragma must be followed by JavaScript source on subsequent lines".into());
    }
    let directive = pragma.trim();
    let expected = "exec pragma must be a JSON object with supported fields `yield_time_ms` and `max_output_tokens`";
    if directive.is_empty() {
        return Err(expected.into());
    }
    let value: Value = serde_json::from_str(directive).map_err(|e| {
        format!("exec pragma must be valid JSON with supported fields `yield_time_ms` and `max_output_tokens`: {e}")
    })?;
    let object = value.as_object().ok_or_else(|| expected.to_owned())?;
    if let Some(key) = object
        .keys()
        .find(|k| !matches!(k.as_str(), "yield_time_ms" | "max_output_tokens"))
    {
        return Err(format!(
            "exec pragma only supports `yield_time_ms` and `max_output_tokens`; got `{key}`"
        ));
    }
    let field = |name: &str| {
        object
            .get(name)
            .filter(|v| !v.is_null())
            .map(|v| {
                spec::integer_value(v).map_err(|_| {
                    format!(
                        "exec pragma field `{name}` must be a non-negative safe integer, got {v}"
                    )
                })
            })
            .transpose()
    };
    Ok(ParsedExecSource {
        code: rest.to_owned(),
        yield_time_ms: field("yield_time_ms")?,
        max_output_tokens: field("max_output_tokens")?.map(spec::token_budget),
    })
}

fn phase_transition(phase: &AtomicU8, next: u8) -> bool {
    phase
        .compare_exchange(CELL_RUNNING, next, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

impl LiveCell {
    fn spawn(launch: CellLaunch) -> Self {
        let (updates_tx, updates) = mpsc::unbounded_channel();
        let (terminate, terminate_rx) = oneshot::channel();
        let interrupt = Interrupt::new();
        let phase = Arc::new(AtomicU8::new(CELL_RUNNING));
        let actor_span = info_span!(
            target: "nanocode_code_mode", "code_mode.cell_actor",
            otel.kind = "internal", otel.status_code = Empty,
            session.id = launch.context.session_id.as_str(),
            tool.call_id = launch.context.call_id.as_str(),
            cell.id = launch.id, runtime.first_event_ns = Empty, runtime.event_count = Empty,
            host.reused = Empty, host.wait_ns = Empty, host.termination_ns = Empty,
            status = Empty, duration_ns = Empty,
        );
        let id = launch.id;
        let turn_id = launch.turn_id;
        let tools = Arc::clone(&launch.tools);
        let origin_call_id = launch.context.call_id.clone();
        let session_id = launch.context.session_id.clone();
        let finished = Arc::new(Signal::new());
        let guard = Fire(Arc::clone(&finished));
        let content_seen = launch
            .journaling
            .as_ref()
            .and_then(|(_, p)| p.as_ref())
            .map_or(0, |p| p.content_returned);
        let record = launch.journaling.as_ref().map(|(r, _)| Arc::clone(r));
        let obs = Arc::new(ObsLock::new(CellObservationState {
            updates,
            replay: VecDeque::new(),
            replayed_calls: Vec::new(),
            buffered: ObservationBuffer::default(),
            receipts: Vec::new(),
            streamed: 0,
            streamed_bytes: 0,
            content_seen,
            running: Vec::new(),
            yielded: false,
            truncated: false,
        }));
        spawn(
            run_cell_actor(
                launch,
                updates_tx,
                terminate_rx,
                interrupt.clone(),
                Arc::clone(&phase),
            )
            .instrument(actor_span)
            .map(move |()| drop(guard)),
        );
        Self {
            tools,
            id,
            origin_call_id,
            session_id,
            turn_id: AtomicU64::new(turn_id),
            obs,
            observers: Atom::default(),
            phase,
            interrupt,
            terminate: Slot::new(Some(terminate)),
            finished,
            relay: Slot::default(),
            record,
        }
    }

    fn retire(&self) -> Option<CellJournals> {
        let record = self.record.as_ref()?;
        record.update(|s| s.life = CellLife::Retired);
        record.forget()
    }

    fn detach(&self, sink: Box<dyn CodeModeObserver>) {
        if !self.relay.is_empty() {
            return;
        }
        let stop = Arc::new(Notify::new());
        let done = Arc::new(Signal::new());
        let guard = Fire(Arc::clone(&done));
        if let Some(prev) = self.relay.put((Arc::clone(&stop), done)) {
            self.relay.put(prev);
            return;
        }
        let Some(claim) = self.try_claim() else {
            self.relay.take();
            return;
        };
        let obs = Arc::clone(&self.obs);
        spawn(async move {
            let (_guard, _claim) = (guard, claim);
            let mut state = obs.lock().await;
            relay_cell_updates(state.state.as_mut().expect("held"), stop, sink).await;
        });
    }

    fn claim(&self) -> Arc<()> {
        self.observers.update(|held| {
            held.upgrade().unwrap_or_else(|| {
                let c = Arc::new(());
                *held = Arc::downgrade(&c);
                c
            })
        })
    }

    fn try_claim(&self) -> Option<Arc<()>> {
        self.observers.try_update(|held| {
            (held.strong_count() == 0).then(|| {
                let c = Arc::new(());
                *held = Arc::downgrade(&c);
                c
            })
        })
    }

    async fn observe(
        &self,
        _claim: Arc<()>,
        started_at: ObservationStart,
        mode: ObservationMode,
        max_output_tokens: Option<usize>,
        carrier: Option<(&str, Option<&str>)>,
        observer: &mut dyn CodeModeObserver,
    ) -> (CodeModeExecution, bool) {
        let mut obs = self.obs.lock().await;
        observe_cell(
            self,
            obs.state.as_mut().expect("held"),
            started_at,
            mode,
            max_output_tokens,
            carrier,
            observer,
        )
        .await
    }

    async fn finish_relay(&self, stop: bool) {
        if let Some((notify, done)) = self.relay.take() {
            if stop {
                notify.notify_one();
            }
            done.wait().await;
        }
    }

    async fn begin_observation(&self) -> Option<Arc<()>> {
        loop {
            self.finish_relay(true).await;
            if let Some(claim) = self.try_claim() {
                return Some(claim);
            }
            if self.relay.is_empty() {
                return None;
            }
        }
    }

    fn yielded(&self) {
        self.tools.cell_observed(&self.origin_call_id, false);
        if self.phase.load(Ordering::Acquire) == CELL_CLOSED {
            self.tools.cell_observed(&self.origin_call_id, true);
        }
    }

    fn request_terminate(&self) {
        if phase_transition(&self.phase, CELL_TERMINATING)
            && let Some(term) = self.terminate.take()
        {
            self.interrupt.raise();
            let _ = term.send(());
        }
    }

    async fn join_and_observe(&self, observer: &mut dyn CodeModeObserver) {
        self.finished.wait().await;
        self.finish_relay(true).await;
        let claim = self.claim();
        let _ = self
            .observe(
                claim,
                ObservationStart::Instant(now()),
                ObservationMode::Terminate,
                None,
                None,
                observer,
            )
            .await;
    }

    async fn join(&self) {
        self.finished.wait().await;
        self.finish_relay(false).await;
    }
}

impl Drop for LiveCell {
    fn drop(&mut self) {
        self.request_terminate();
    }
}

struct Preemption {
    signal: watch::Receiver<(u64, u64)>,
    turn: u64,
    seen: u64,
    consumed: Arc<AtomicU64>,
}

impl Preemption {
    fn take(&self) -> bool {
        let (turn, generation) = *self.signal.borrow();
        if turn != self.turn || generation == self.seen {
            return false;
        }
        self.consumed.store(generation, Ordering::Release);
        true
    }
}

enum ObservationMode {
    Started(Duration, Preemption, bool),
    YieldAfter(Duration, Duration, Option<Preemption>, bool),
    Terminate,
}

#[derive(Clone, Copy)]
enum ObservationStart {
    Instant(Instant),
    WallMs(u64),
}

impl ObservationStart {
    fn elapsed_secs(self) -> f64 {
        match self {
            Self::Instant(t) => elapsed(t).as_secs_f64(),
            Self::WallMs(ms) => {
                Duration::from_millis(nanocode_platform::unix_millis().saturating_sub(ms))
                    .as_secs_f64()
            }
        }
    }
}

async fn relay_cell_updates(
    obs: &mut CellObservationState,
    stop: Arc<Notify>,
    mut sink: Box<dyn CodeModeObserver>,
) {
    loop {
        let update = nanocode_sync::select! {
            () = stop.notified() => break,
            u = obs.updates.recv() => u,
        };
        let Some(mut update) = update else {
            sink.completed();
            break;
        };
        let terminal = matches!(
            update,
            CellUpdate::Completed
                | CellUpdate::Terminated
                | CellUpdate::ScriptFailed(_)
                | CellUpdate::HostFailed(_)
        );
        match &mut update {
            CellUpdate::Started {
                call_id,
                name,
                input,
                delivered,
                logged,
                ..
            } => {
                if *logged {
                    sink.update(CodeModeUpdate::NestedCallStarted {
                        call_id,
                        name,
                        input,
                    });
                }
                *delivered = true;
            }
            CellUpdate::NestedCall(c) => {
                if c.logged {
                    sink.update(CodeModeUpdate::NestedCallCompleted(&c.call));
                }
                c.delivered = true;
            }
            CellUpdate::Notification {
                notification,
                delivered,
                ..
            } => {
                sink.update(CodeModeUpdate::Notification(notification));
                *delivered = true;
            }
            _ => {}
        }
        obs.replay.push_back(update);
        if terminal {
            sink.completed();
            break;
        }
    }
}

fn push_text(obs: &mut CellObservationState, text: String) {
    obs.buffered
        .content
        .push(ToolOutputContent::InputText { text });
}

async fn observe_cell(
    cell: &LiveCell,
    obs: &mut CellObservationState,
    started_at: ObservationStart,
    mode: ObservationMode,
    max_output_tokens: Option<usize>,
    carrier: Option<(&str, Option<&str>)>,
    observer: &mut dyn CodeModeObserver,
) -> (CodeModeExecution, bool) {
    let (mut execution, running) =
        observe_updates(cell, obs, started_at, mode, max_output_tokens, observer).await;
    if !obs.replayed_calls.is_empty() {
        let mut replayed = std::mem::take(&mut obs.replayed_calls);
        replayed.append(&mut execution.nested_calls);
        execution.nested_calls = replayed;
    }
    for notice in cell.tools.session_notices(&cell.session_id) {
        execution
            .notifications
            .push(CodeModeNotification::new(&cell.origin_call_id, notice));
    }
    if (running || mutated(Mutation::FinishedAdvancesReturned))
        && let Some(record) = &cell.record
    {
        record.update(|s| s.content_returned = obs.content_seen);
    }
    obs.truncated |= execution.truncated;
    if !running {
        if execution.success
            && !obs.truncated
            && let Some((call_id, turn_id)) = carrier
        {
            for receipt in obs.receipts.drain(..) {
                receipt.carried_by_in_turn(call_id, turn_id);
            }
        } else {
            obs.receipts.clear();
        }
    }
    (execution, running)
}

#[allow(clippy::too_many_lines)]
async fn observe_updates(
    cell: &LiveCell,
    obs: &mut CellObservationState,
    started_at: ObservationStart,
    mode: ObservationMode,
    max_output_tokens: Option<usize>,
    observer: &mut dyn CodeModeObserver,
) -> (CodeModeExecution, bool) {
    let tools = cell.tools.as_ref();
    let (yield_after, quiet_until, terminating, mut preempt, started, mut awaits_commands) =
        match mode {
            ObservationMode::Started(y, p, def) => (Some(y), None, false, Some(p), true, def),
            ObservationMode::YieldAfter(y, q, p, def) => (Some(y), Some(q), false, p, false, def),
            ObservationMode::Terminate => (None, None, true, None, false, false),
        };
    let mut awaited = Vec::new();
    let mut notice = (!terminating).then(|| tools.session_notice(&cell.session_id));
    let mut preempt_rem = None;
    if started
        && notice
            .as_mut()
            .is_some_and(|n| n.as_mut().now_or_never().is_some())
    {
        notice = None;
        preempt_rem = Some(obs.updates.len() + obs.replay.len());
    }
    let mut yield_deadline = yield_after.and_then(|y| now().checked_add(y));
    let mut quiet_deadline = quiet_until
        .and_then(|q| now().checked_add(q))
        .filter(|q| yield_deadline.is_some_and(|d| *q > d));
    let mut yield_timer = yield_after.map(|y| Box::pin(nanocode_platform::sleep(y)));
    let mut yield_fired = false;
    let mut replaying = cell
        .record
        .as_ref()
        .is_some_and(|r| r.status(|s| s.life.replaying()));
    let mut holding = false;
    let mut stream_open = false;
    let mut stream_timer = Box::pin(nanocode_platform::sleep(STREAM_OUTPUT_AFTER));
    let finish = |status: &str, ok: bool, obs: &mut CellObservationState| {
        let buf = take_buffered(obs);
        (
            observed_execution(tools, status, ok, started_at, buf, max_output_tokens),
            false,
        )
    };
    loop {
        if !awaited.is_empty()
            && !obs.running.iter().any(|c| awaited.contains(&c.call_id))
            && let Some(after) = yield_after
        {
            awaited.clear();
            yield_deadline = now().checked_add(after);
            yield_timer = Some(Box::pin(nanocode_platform::sleep(after)));
            yield_fired = false;
        }
        let mut yield_elapsed =
            !replaying && (yield_fired || yield_deadline.is_some_and(|d| d <= now()));
        if yield_elapsed
            && preempt_rem.is_none()
            && std::mem::take(&mut awaits_commands)
            && let Some(until) = commands_return_by(tools, &obs.running)
            && let Some(rem) = until.checked_duration_since(now())
        {
            awaited = obs.running.iter().map(|c| c.call_id.clone()).collect();
            yield_deadline = Some(until);
            yield_timer = Some(Box::pin(nanocode_platform::sleep(rem)));
            yield_fired = false;
            yield_elapsed = false;
            observer.yield_extended(rem);
        }
        if yield_elapsed
            && preempt_rem.is_none()
            && nothing_to_report(obs)
            && let Some(deadline) = quiet_deadline.take()
            && let Some(rem) = deadline.checked_duration_since(now())
        {
            yield_deadline = Some(deadline);
            yield_timer = Some(Box::pin(nanocode_platform::sleep(rem)));
            yield_fired = false;
            yield_elapsed = false;
            holding = true;
        }
        if preempt_rem.is_none()
            && (preempt.as_ref().is_some_and(Preemption::take) || yield_elapsed)
        {
            preempt_rem = Some(obs.updates.len() + obs.replay.len());
        }
        let preempted = preempt_rem.is_some();
        if preempt_rem == Some(0) {
            return yielded_observation(tools, cell.id, started_at, obs, max_output_tokens).await;
        }
        let update = if let Some(u) = obs.replay.pop_front() {
            Some(u)
        } else if preempted {
            obs.updates.recv().await
        } else {
            nanocode_sync::select! {
                () = async {
                    match preempt.as_mut() {
                        Some(p) => loop {
                            if p.signal.changed().await.is_err() {
                                std::future::pending::<()>().await;
                            }
                            if p.take() {
                                break;
                            }
                        },
                        None => std::future::pending().await,
                    }
                }, if !preempted => {
                    preempt_rem = Some(obs.updates.len() + obs.replay.len());
                    continue;
                }
                () = maybe_fut(notice.as_mut()), if !preempted => {
                    notice = None;
                    preempt_rem = Some(obs.updates.len() + obs.replay.len());
                    continue;
                }
                () = maybe_fut(yield_timer.as_mut()), if !yield_fired => {
                    yield_fired = true;
                    continue;
                }
                () = stream_timer.as_mut(), if !terminating && !stream_open => {
                    stream_open = true;
                    stream_output(&cell.origin_call_id, obs, observer);
                    continue;
                }
                u = obs.updates.recv() => u,
            }
        };
        if let Some(rem) = &mut preempt_rem {
            *rem = rem.saturating_sub(1);
        }
        let reported = holding
            && matches!(
                update,
                Some(
                    CellUpdate::NestedCall(_)
                        | CellUpdate::Content(_)
                        | CellUpdate::Notification { buffered: true, .. }
                )
            );
        if stream_open
            && matches!(
                update,
                Some(
                    CellUpdate::Started { .. }
                        | CellUpdate::NestedCall(_)
                        | CellUpdate::Notification { .. }
                )
            )
        {
            stream_output(&cell.origin_call_id, obs, observer);
        }
        match update {
            Some(CellUpdate::Started {
                call_id,
                name,
                input,
                started,
                delivered,
                logged,
            }) => {
                obs.running.push(RunningCall {
                    call_id: call_id.clone(),
                    input: Arc::clone(&input),
                    name: name.clone(),
                    started,
                });
                if logged && !delivered {
                    observer.update(CodeModeUpdate::NestedCallStarted {
                        call_id: &call_id,
                        name: &name,
                        input: &input,
                    });
                }
            }
            Some(CellUpdate::NestedCall(mut c)) => {
                obs.running.retain(|r| r.call_id != c.call.call_id);
                if c.call.structured_result.get("code").and_then(Value::as_str)
                    == Some(CALL_INTERRUPTED)
                {
                    obs.buffered.abandoned.push(c.call.name.clone());
                }
                obs.buffered.returned += 1;
                obs.buffered.failed += u64::from(!c.call.success);
                obs.buffered.statuses.push(call_status(&c.call));
                obs.buffered.latest = Some((
                    c.call.name.clone(),
                    output_tail(match &c.call.output {
                        ToolOutputBody::Text(t) => t.clone(),
                        ToolOutputBody::Content(items) => content_text(items),
                    }),
                ));
                if c.logged && !c.delivered {
                    observer.update(CodeModeUpdate::NestedCallCompleted(&c.call));
                }
                obs.receipts.append(&mut c.receipts);
                if c.logged {
                    obs.buffered.nested_calls.push(c);
                }
            }
            Some(CellUpdate::Notification {
                notification,
                delivered,
                buffered,
            }) => {
                if !delivered {
                    observer.update(CodeModeUpdate::Notification(&notification));
                }
                if buffered {
                    obs.buffered.notifications.push(notification);
                }
            }
            Some(CellUpdate::Content(item)) => {
                obs.content_seen += 1;
                let unstreamed = obs.buffered.content.len() > obs.streamed;
                match (obs.buffered.content.last_mut(), item) {
                    (
                        Some(ToolOutputContent::InputText { text: last }),
                        ToolOutputContent::InputText { text },
                    ) if unstreamed => {
                        last.push('\n');
                        last.push_str(&text);
                    }
                    (_, item) => obs.buffered.content.push(item),
                }
                if stream_open && obs.replay.is_empty() && obs.updates.is_empty() {
                    stream_output(&cell.origin_call_id, obs, observer);
                }
            }
            Some(CellUpdate::Replayed(calls)) => {
                replaying = false;
                obs.replayed_calls = calls;
            }
            Some(CellUpdate::Yielded) if terminating => {}
            Some(CellUpdate::Yielded) => {
                return yielded_observation(tools, cell.id, started_at, obs, max_output_tokens)
                    .await;
            }
            Some(CellUpdate::Completed) => {
                if obs.buffered.content.is_empty() && obs.buffered.returned > 0 {
                    let text = if obs.yielded {
                        format!(
                            "{SILENT_SINCE_YIELD}{}",
                            returned_summary(&obs.buffered, " since then")
                        )
                    } else {
                        format!(
                            "The script printed nothing.{}",
                            returned_summary(&obs.buffered, "")
                        )
                    };
                    push_text(obs, text);
                }
                push_abandoned(
                    obs,
                    "the script ended without awaiting them",
                    "Await every call whose result or effect matters.",
                );
                return finish(COMPLETED_STATUS, true, obs);
            }
            Some(CellUpdate::Terminated) => {
                push_abandoned(
                    obs,
                    "the script was terminated",
                    "Check what each did before calling it again.",
                );
                if terminating {
                    let text = output_tail(content_text(&obs.buffered.content));
                    stream_output(&cell.origin_call_id, obs, observer);
                    if !text.is_empty() {
                        observer.cell_terminated(&cell.origin_call_id, &text);
                    }
                }
                return finish("Script terminated", true, obs);
            }
            Some(CellUpdate::ScriptFailed(msg)) => {
                let ab = abandoned_calls(
                    obs,
                    "the script failed",
                    "A rejected call fails the script as soon as it is awaited, also through Promise.all; use Promise.allSettled, or try/catch around each call, so the other calls finish.",
                );
                push_text(obs, format!("Script error:\n{msg}{ab}"));
                return finish("Script failed", false, obs);
            }
            Some(CellUpdate::HostFailed(msg)) => {
                push_text(obs, msg);
                return finish("Script failed", false, obs);
            }
            None => {
                push_text(obs, "local code-mode cell ended before a result".into());
                return finish("Script failed", false, obs);
            }
        }
        if reported && preempt_rem.is_none() {
            preempt_rem = Some(obs.updates.len() + obs.replay.len());
        }
    }
}

fn push_abandoned(obs: &mut CellObservationState, when: &str, advice: &str) {
    let ab = abandoned_calls(obs, when, advice);
    if !ab.is_empty() {
        push_text(obs, ab.trim_start().to_owned());
    }
}

fn take_buffered(obs: &mut CellObservationState) -> ObservationBuffer {
    obs.streamed = 0;
    obs.streamed_bytes = 0;
    std::mem::take(&mut obs.buffered)
}

fn content_text(content: &[ToolOutputContent]) -> String {
    content
        .iter()
        .filter_map(|item| match item {
            ToolOutputContent::InputText { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn output_tail(text: String) -> String {
    if text.len() <= TERMINATED_OUTPUT_BYTES {
        return text;
    }
    let start = text.ceil_char_boundary(text.len() - TERMINATED_OUTPUT_BYTES);
    format!("…\n{}", &text[start..])
}

fn stream_output(
    call_id: &str,
    obs: &mut CellObservationState,
    observer: &mut dyn CodeModeObserver,
) {
    let start = obs.streamed.min(obs.buffered.content.len());
    obs.streamed = obs.buffered.content.len();
    if obs.streamed_bytes >= STREAMED_OUTPUT_BYTES {
        return;
    }
    let mut text = content_text(&obs.buffered.content[start..]);
    if text.is_empty() {
        return;
    }
    let room = STREAMED_OUTPUT_BYTES - obs.streamed_bytes;
    if text.len() > room {
        text.truncate(text.floor_char_boundary(room));
        text.push_str("\n… the rest of the output arrives with the cell's result");
        obs.streamed_bytes = STREAMED_OUTPUT_BYTES;
    } else {
        obs.streamed_bytes += text.len();
    }
    observer.update(CodeModeUpdate::Notification(&CodeModeNotification::new(
        call_id, text,
    )));
}

fn abandoned_calls(obs: &mut CellObservationState, when: &str, advice: &str) -> String {
    let mut names = BTreeMap::<String, usize>::new();
    for name in std::mem::take(&mut obs.buffered.abandoned)
        .into_iter()
        .chain(std::mem::take(&mut obs.running).into_iter().map(|r| r.name))
    {
        *names.entry(name).or_default() += 1;
    }
    if names.is_empty() {
        return String::new();
    }
    let list = names
        .iter()
        .map(|(n, c)| format!("{c} {n}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "\n\nNested calls that had not returned when {when} were abandoned: {list}. Whether each took effect is unknown. {advice}"
    )
}

fn bounded_call_wait(input: &Value) -> Option<Duration> {
    let pos = |k: &str, scale: f64| {
        input
            .get(k)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| (v * scale).round() as u64)
    };
    let ms = pos("wait_seconds", 1_000.0).or_else(|| pos("timeout_ms", 1.0))?;
    Some(Duration::from_millis(
        ms.min(MAX_BOUNDED_WAIT_MS).saturating_add(BOUNDED_GRACE_MS),
    ))
}

fn commands_return_by(tools: &dyn CodeModeToolset, running: &[RunningCall]) -> Option<Instant> {
    running
        .iter()
        .try_fold(None, |latest: Option<Instant>, c| {
            let within = tools
                .returns_within(&c.name, &c.input)
                .or_else(|| bounded_call_wait(&c.input))?;
            let until = c.started.checked_add(within)?;
            Some(Some(latest.map_or(until, |l| l.max(until))))
        })
        .flatten()
}

fn nothing_to_report(obs: &CellObservationState) -> bool {
    obs.buffered.content.is_empty()
        && obs.buffered.returned == 0
        && obs.buffered.notifications.is_empty()
        && obs.updates.is_empty()
        && obs.replay.is_empty()
}

async fn yielded_observation(
    tools: &dyn CodeModeToolset,
    cell_id: u64,
    started_at: ObservationStart,
    obs: &mut CellObservationState,
    max_output_tokens: Option<usize>,
) -> (CodeModeExecution, bool) {
    let running = std::mem::take(&mut obs.running);
    let mut buf = take_buffered(obs);
    if buf.content.is_empty() && (buf.returned > 0 || !running.is_empty()) {
        let mut text = format!(
            "{SILENT_SINCE_YIELD}{}",
            returned_summary(&buf, " since then")
        );
        if !running.is_empty() {
            text.push_str(STILL_RUNNING);
            for call in &running {
                text.push_str(&running_status(tools, call).await);
            }
        }
        buf.content.push(ToolOutputContent::InputText { text });
    }
    obs.running = running;
    obs.yielded = true;
    (
        observed_execution(
            tools,
            &format!("{RUNNING_STATUS}{cell_id}"),
            true,
            started_at,
            buf,
            max_output_tokens,
        ),
        true,
    )
}

fn call_status(call: &NestedToolCall) -> String {
    let outcome = match call
        .structured_result
        .get("exit_code")
        .and_then(Value::as_i64)
    {
        Some(code) => format!("exit code {code}"),
        None if call.success => "returned".into(),
        None => "failed".into(),
    };
    format!(
        "- {} {outcome} after {:.1} s",
        call.name,
        Duration::from_nanos(call.duration_ns).as_secs_f64()
    )
}

fn returned_summary(buf: &ObservationBuffer, since: &str) -> String {
    let Some((name, tail)) = &buf.latest else {
        return String::new();
    };
    format!(
        " {} nested call(s) returned{since}, {} of them failed:\n{}\nThe latest, {name}, returned:\n{tail}",
        buf.returned,
        buf.failed,
        output_tail(buf.statuses.join("\n"))
    )
}

async fn running_status(tools: &dyn CodeModeToolset, call: &RunningCall) -> String {
    let mut text = format!("\n- {}", call.name);
    if let Some(desc) = call.input.get("description").and_then(Value::as_str) {
        text.push_str(&format!(" ({desc})"));
    }
    text.push_str(&format!(
        "{RUNNING_FOR}{:.1} s",
        elapsed(call.started).as_secs_f64()
    ));
    match tools
        .running_output(&call.call_id)
        .await
        .as_deref()
        .map(str::trim_end)
    {
        Some("") => text.push_str(NOTHING_YET),
        Some(out) => {
            text.push_str(RUNNING_OUTPUT);
            text.push_str(&output_tail(out.to_owned()));
        }
        None => {}
    }
    text
}

fn terminated_execution(
    tools: &dyn CodeModeToolset,
    started_at: Instant,
    budget: usize,
) -> CodeModeExecution {
    observed_execution(
        tools,
        "Script terminated",
        true,
        ObservationStart::Instant(started_at),
        ObservationBuffer::default(),
        Some(budget),
    )
}

fn observed_execution(
    tools: &dyn CodeModeToolset,
    status: &str,
    success: bool,
    started_at: ObservationStart,
    mut buf: ObservationBuffer,
    max_output_tokens: Option<usize>,
) -> CodeModeExecution {
    let observations: Vec<_> = buf
        .nested_calls
        .iter()
        .map(|o| CodeModeToolObservation {
            call: &o.call,
            process_trace: o.process_trace.as_ref(),
        })
        .collect();
    tools.append_observation_content(&observations, &mut buf.content);
    let (content, truncated) = output::truncate_content(buf.content, max_output_tokens);
    buf.nested_calls.sort_unstable_by_key(|c| c.id);
    CodeModeExecution {
        cell: None,
        output: with_status(status, started_at.elapsed_secs(), content),
        success,
        nested_calls: buf.nested_calls.into_iter().map(|c| c.call).collect(),
        notifications: buf.notifications,
        truncated,
    }
}

struct CellCalls<'a> {
    pending_calls: InOrder<CallFuture<'a>>,
    unstarted: Arc<AtomicUsize>,
    pending_receipts: PendingCallReceipts,
    unlogged: UnloggedCalls,
    deferred: VecDeque<(u64, String, Box<str>, bool, Instant)>,
    limits: Limits,
    updates: &'a mpsc::UnboundedSender<CellUpdate>,
    record: Option<Arc<CellRecord>>,
    tools: &'a dyn CodeModeToolset,
    context: &'a OwnedToolContext,
    actor_started_at: Instant,
}

impl CellCalls<'_> {
    fn dispatch(&mut self, id: u64, name: String, input: Value, host: bool) {
        if self.pending_calls.len() >= self.limits.nested {
            let text = input.to_string().into_boxed_str();
            if self.record.is_some() {
                self.queue(id, name.clone(), input, host);
            }
            self.deferred.push_back((id, name, text, host, now()));
            return;
        }
        self.start(id, name, input, host, false, None);
    }

    fn resume_deferred(&mut self) {
        while self.pending_calls.len() < self.limits.nested
            && let Some((id, name, text, host, queued_at)) = self.deferred.pop_front()
        {
            let input = serde_json::from_str(&text).expect("a JSON value's text parses");
            self.start(id, name, input, host, false, Some(queued_at));
        }
    }

    fn start(
        &mut self,
        id: u64,
        name: String,
        input: Value,
        host: bool,
        recovering: bool,
        queued_at: Option<Instant>,
    ) {
        let nested_call_id = format!("{}/code-{id}", self.context.call_id);
        let persists = self
            .record
            .as_ref()
            .is_some_and(|r| r.persistence.is_some());
        let journaled = self.record.as_ref().and_then(|record| {
            let shared = Arc::new(JournaledCall {
                id,
                call_id: nested_call_id.clone(),
                name: name.clone(),
                input: input.clone(),
                host,
                state: JournaledCallState::Running,
            });
            record.update(|s| s.calls.insert(id, Arc::clone(&shared)));
            persists.then(|| JournaledCall::clone(&shared))
        });
        let started = now();
        let input = Arc::new(input);
        let count = self.unlogged.counts.entry(name.clone()).or_default();
        *count += 1;
        let admitted = *count;
        let logged = admitted <= LOGGED_PER_TOOL;
        let how = match self.limits.guard {
            _ if recovering => Nested::Recover,
            Some(g) if admitted > g.calls_per_tool => Nested::Refuse(g.calls_per_tool),
            _ => Nested::Run,
        };
        let run = matches!(how, Nested::Run);
        let cell_gate = self.context.cell_gate.as_ref();
        let external = run && cell_gate.is_some_and(|g| g.needs_row(&name));
        let gate = cell_gate.filter(|g| external && !g.gated()).map(Arc::clone);
        let recorded_first =
            external || (run && cell_gate.is_none() && !mutated(Mutation::UnrecordedCallRuns));
        self.pending_receipts.calls.insert(
            id,
            PendingCall {
                call_id: nested_call_id.clone(),
                name: name.clone(),
                input: Arc::clone(&input),
                started,
                started_after_ns: ns_between(started, self.actor_started_at),
                logged,
            },
        );
        let _ = self.updates.send(CellUpdate::Started {
            call_id: nested_call_id,
            name: name.clone(),
            input: Arc::clone(&input),
            started,
            delivered: false,
            logged,
        });
        if persists {
            self.unstarted.fetch_add(1, Ordering::AcqRel);
        }
        let (tools, context, actor_started) = (self.tools, self.context, self.actor_started_at);
        let queued_ns = queued_at.map_or(0, |at| ns_between(started, at));
        self.pending_calls.push(Box::pin(journaled_call(
            self.record.clone(),
            journaled,
            Arc::clone(&self.unstarted),
            (gate, recorded_first),
            move |refused| {
                execute_nested_call(
                    tools,
                    id,
                    name,
                    host,
                    input,
                    context,
                    actor_started,
                    how,
                    refused,
                    (logged, queued_ns),
                )
            },
        )));
    }

    fn queue(&self, id: u64, name: String, input: Value, host: bool) {
        if let Some(record) = &self.record {
            let queued = Arc::new(JournaledCall {
                id,
                call_id: format!("{}/code-{id}", self.context.call_id),
                name,
                input,
                host,
                state: JournaledCallState::Queued,
            });
            record.update(|s| s.calls.insert(id, Arc::clone(&queued)));
            record.journal(id);
        }
    }
}

fn hold_cell(worker: &mut Worker, cell_id: u64, record: Option<&CellRecord>) -> bool {
    let Some(record) = record else {
        return false;
    };
    if worker.hold(cell_id).is_ok() {
        true
    } else {
        record.update(|s| s.unsupported = true);
        false
    }
}

fn release_cell(
    worker: &mut Worker,
    cell_id: u64,
    record: &CellRecord,
    calls: &mut CellCalls<'_>,
) -> Result<(), String> {
    let undelivered = record.update(|s| {
        s.life = s.life.holding(false);
        let (running, rest) = std::mem::take(&mut s.calls)
            .into_iter()
            .partition::<nanocode_sync::OrdMap<_, _>, _>(|(_, c)| {
                matches!(c.state, JournaledCallState::Running)
            });
        s.calls = running;
        rest
    });
    for (_, call) in undelivered {
        let call = Arc::unwrap_or_clone(call);
        match call.state {
            JournaledCallState::Completed { encoded, success } => {
                worker.send_tool_result(cell_id, call.id, encoded, success)?;
            }
            JournaledCallState::Queued => {
                calls.dispatch(call.id, call.name, call.input, call.host);
            }
            JournaledCallState::Running => {}
        }
    }
    worker.release(cell_id)
}

fn resume_replayed(
    worker: &mut Worker,
    cell_id: u64,
    plan: &ReplayPlan,
    held: bool,
    calls: &mut CellCalls<'_>,
) -> Result<(), String> {
    for call in &plan.calls {
        if matches!(call.state, JournaledCallState::Queued) {
            if held {
                calls.queue(call.id, call.name.clone(), call.input.clone(), call.host);
            } else {
                calls.dispatch(call.id, call.name.clone(), call.input.clone(), call.host);
            }
        } else if !held
            && matches!(call.state, JournaledCallState::Running)
            && !plan.outcomes.contains_key(&call.call_id)
        {
            calls.start(
                call.id,
                call.name.clone(),
                call.input.clone(),
                call.host,
                true,
                None,
            );
        } else {
            let (encoded, success) = plan.outcome(call);
            if held {
                if let Some(record) = &calls.record {
                    let mut j = call.clone();
                    j.state = JournaledCallState::Completed { encoded, success };
                    let j = Arc::new(j);
                    record.update(|s| s.calls.insert(call.id, Arc::clone(&j)));
                    record.journal(call.id);
                }
            } else {
                worker.send_tool_result(cell_id, call.id, encoded, success)?;
            }
        }
    }
    Ok(())
}

fn send_completed_call(
    worker: &mut Worker,
    cell_id: u64,
    completed: CompletedNestedCall,
    pending_receipts: &mut PendingCallReceipts,
    record: Option<&CellRecord>,
    held: bool,
    running: bool,
) -> Result<bool, String> {
    let CompletedNestedCall {
        id,
        input,
        mut call,
        process_trace,
        receipts,
        encoded,
    } = completed;
    let success = call.success;
    let logged = pending_receipts.calls.remove(&id).is_none_or(|p| p.logged);
    call.input = Arc::unwrap_or_clone(input);
    call.settled_after_script = !running;
    let receipts = if running || mutated(Mutation::BindsPostCell) {
        receipts
    } else {
        Vec::new()
    };
    let encoded = match encoded {
        Some(e) => e,
        None => serde_json::to_string(&call.structured_result)
            .map_err(|e| format!("failed to encode Code Mode tool result: {e}"))?,
    };
    let _ = pending_receipts
        .updates
        .send(CellUpdate::NestedCall(ObservedNestedCall {
            id,
            call,
            process_trace,
            delivered: false,
            logged,
            receipts,
        }));
    if let Some(record) = record {
        let kept = record.update(|s| {
            if !held {
                s.calls.remove(&id);
                return false;
            }
            let Some(j) = s.calls.get_mut(&id) else {
                s.unsupported = true;
                return false;
            };
            Arc::make_mut(j).state = JournaledCallState::Completed {
                encoded: encoded.clone(),
                success,
            };
            true
        });
        if kept {
            record.journal(id);
            return Ok(true);
        }
    }
    if running {
        worker.send_tool_result(cell_id, id, encoded, success)?;
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn drive_cell(
    worker: &mut Worker,
    cell_id: u64,
    parent_call_id: &str,
    tools: &dyn CodeModeToolset,
    context: &OwnedToolContext,
    updates: &mpsc::UnboundedSender<CellUpdate>,
    actor_started_at: Instant,
    record: Option<Arc<CellRecord>>,
    mut plan: Option<ReplayPlan>,
    mut hold: Option<watch::Receiver<bool>>,
    limits: Limits,
) -> Result<CellTerminal, String> {
    let mut calls = CellCalls {
        pending_calls: InOrder::new(),
        unstarted: Arc::new(AtomicUsize::new(0)),
        pending_receipts: PendingCallReceipts {
            calls: BTreeMap::new(),
            updates: updates.clone(),
        },
        unlogged: UnloggedCalls {
            parent_call_id: parent_call_id.to_owned(),
            counts: HashMap::new(),
            updates: updates.clone(),
        },
        deferred: VecDeque::new(),
        limits,
        updates,
        record: record.clone(),
        tools,
        context,
        actor_started_at,
    };
    let mut watch = CellWatch::new(limits.guard);
    let mut event_count = 0_u64;
    let mut replaying = plan.is_some();
    let mut suppressed = plan.as_ref().map_or(0, |p| p.content_returned);
    let mut held = hold.as_mut().is_some_and(|r| *r.borrow_and_update())
        && hold_cell(worker, cell_id, record.as_deref());
    let mut flushing: Option<FlushFuture> = None;
    let mut flush_again = false;
    loop {
        nanocode_sync::select! {
            changed = async {
                match hold.as_mut() {
                    Some(r) => r.changed().await.is_ok(),
                    None => std::future::pending().await,
                }
            } => {
                let Some(rx) = hold.as_mut() else {
                    continue;
                };
                if !changed {
                    hold = None;
                    continue;
                }
                let wanted = *rx.borrow_and_update();
                if wanted && !held {
                    held = hold_cell(worker, cell_id, record.as_deref());
                } else if !wanted && held && !replaying {
                    held = false;
                    if let Some(rec) = record.as_deref() {
                        calls.deferred.clear();
                        release_cell(worker, cell_id, rec, &mut calls)?;
                    }
                }
            }
            completed = calls.pending_calls.next(), if !calls.pending_calls.is_empty() => {
                let Some(completed) = completed else {
                    continue;
                };
                match watch.settled(&completed.call, now()) {
                    Watched::Note(text) if !replaying => {
                        let _ = updates.send(CellUpdate::Notification {
                            notification: CodeModeNotification::new(parent_call_id, text),
                            delivered: false,
                            buffered: true,
                        });
                        let _ = updates.send(CellUpdate::Yielded);
                    }
                    Watched::Stop(msg) if !held && !replaying => {
                        return Ok(CellTerminal::Stopped(msg));
                    }
                    _ => {}
                }
                if send_completed_call(
                    worker,
                    cell_id,
                    completed,
                    &mut calls.pending_receipts,
                    record.as_deref(),
                    held,
                    true,
                )? {
                    request_flush(record.as_ref(), &mut flushing, &mut flush_again);
                }
                if !held && !calls.deferred.is_empty() {
                    calls.resume_deferred();
                }
            }
            () = maybe_fut(watch.stall.map(|s| {
                nanocode_platform::sleep(s.saturating_duration_since(now()))
            })), if watch.stall.is_some() && !held && !replaying => {
                return Ok(CellTerminal::Stopped(watch.stalled()));
            }
            () = maybe_fut(flushing.as_mut()), if flushing.is_some() => {
                flushing = None;
                if std::mem::take(&mut flush_again) {
                    request_flush(record.as_ref(), &mut flushing, &mut flush_again);
                }
            }
            event = worker.read_event() => {
                let event = event?;
                event_count = event_count.saturating_add(1);
                if event_count == 1 {
                    record_elapsed("runtime.first_event_ns", actor_started_at);
                }
                if event.cell_id() != cell_id {
                    return Err(format!(
                        "local code-mode host returned cell {} while executing cell {cell_id}",
                        event.cell_id()
                    ));
                }
                match event {
                    RuntimeEvent::ToolCall { id, name, input, host, .. } => {
                        if held {
                            calls.queue(id, name, input, host);
                        } else {
                            calls.dispatch(id, name, input, host);
                        }
                    }
                    RuntimeEvent::Notify { text, .. } if !replaying => {
                        let _ = updates.send(CellUpdate::Notification {
                            notification: CodeModeNotification::new(parent_call_id, text),
                            delivered: false,
                            buffered: true,
                        });
                    }
                    RuntimeEvent::Content { content, .. } => {
                        if suppressed > 0 {
                            suppressed -= 1;
                        } else {
                            let _ = updates.send(CellUpdate::Content(content));
                        }
                    }
                    RuntimeEvent::Yielded { .. } if !replaying => {
                        let _ = updates.send(CellUpdate::Yielded);
                    }
                    RuntimeEvent::Waiting { .. }
                        if !replaying && calls.unstarted.load(Ordering::Acquire) == 0 =>
                    {
                        request_flush(record.as_ref(), &mut flushing, &mut flush_again);
                    }
                    RuntimeEvent::Held { .. } => {
                        if let Some(rec) = record.as_deref() {
                            rec.update(|s| s.life = s.life.holding(true));
                        }
                    }
                    RuntimeEvent::Replayed { .. } => {
                        replaying = false;
                        if let Some(rec) = record.as_deref() {
                            rec.update(|s| s.life = s.life.replayed());
                        }
                        let completed = plan
                            .as_mut()
                            .map_or_else(Vec::new, |p| std::mem::take(&mut p.completed));
                        let _ = updates.send(CellUpdate::Replayed(completed));
                        if let Some(plan) = plan.take() {
                            resume_replayed(worker, cell_id, &plan, held, &mut calls)?;
                        }
                        if held
                            && hold.as_ref().is_some_and(|r| !*r.borrow())
                            && let Some(rec) = record.as_deref()
                        {
                            held = false;
                            release_cell(worker, cell_id, rec, &mut calls)?;
                        }
                    }
                    RuntimeEvent::Diverged { reason, .. } => {
                        warn!(
                            target: "nanocode_code_mode", cell_id, %reason,
                            "a replayed Code Mode cell diverged from its journal"
                        );
                        let msg = plan.as_ref().map_or_else(
                            || replay::divergence_text(None, cell_id, &reason),
                            |p| p.divergence(cell_id, &reason),
                        );
                        return Ok(CellTerminal::Diverged(msg));
                    }
                    event @ (RuntimeEvent::Done { .. } | RuntimeEvent::Error { .. }) => {
                        Span::current().record("runtime.event_count", event_count);
                        start_journaled_calls(
                            &mut calls.pending_calls,
                            &calls.unstarted,
                            &mut flushing,
                        )
                        .await;
                        while !calls.pending_calls.is_empty() {
                            nanocode_sync::select! {
                                completed = calls.pending_calls.next() => {
                                    if let Some(c) = completed
                                        && send_completed_call(
                                            worker,
                                            cell_id,
                                            c,
                                            &mut calls.pending_receipts,
                                            record.as_deref(),
                                            held,
                                            false,
                                        )?
                                    {
                                        request_flush(record.as_ref(), &mut flushing, &mut flush_again);
                                    }
                                }
                                () = maybe_fut(flushing.as_mut()), if flushing.is_some() => {
                                    flushing = None;
                                    if std::mem::take(&mut flush_again) {
                                        request_flush(record.as_ref(), &mut flushing, &mut flush_again);
                                    }
                                }
                            }
                        }
                        return Ok(match event {
                            RuntimeEvent::Done { stored, .. } => CellTerminal::Completed(stored),
                            RuntimeEvent::Error { message, stored, .. } => {
                                CellTerminal::ScriptFailed(message, stored)
                            }
                            _ => unreachable!(),
                        });
                    }
                    _ => {}
                }
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
async fn run_cell_actor(
    launch: CellLaunch,
    updates: mpsc::UnboundedSender<CellUpdate>,
    mut terminate: oneshot::Receiver<()>,
    interrupt: Interrupt,
    phase: Arc<AtomicU8>,
) {
    let started_at = now();
    let host_wait = now();
    let taken = cfg!(target_family = "wasm")
        .then(|| launch.host.take())
        .flatten();
    let reused = taken.is_some();
    let mut worker = match taken {
        Some(w) => w,
        None => match spawn_worker().await {
            Ok(w) => w,
            Err(msg) => {
                record_span_outcome(&Span::current(), false, started_at);
                let _ = updates.send(if phase_transition(&phase, CELL_CLAIMED) {
                    CellUpdate::HostFailed(msg)
                } else {
                    CellUpdate::Terminated
                });
                phase.store(CELL_CLOSED, Ordering::Release);
                return;
            }
        },
    };
    record_elapsed("host.wait_ns", host_wait);
    Span::current().record("host.reused", reused);
    let (record, mut plan, hold) = match launch.journaling {
        Some((r, p)) => {
            let h = r.hold.subscribe();
            (Some(r), p, Some(h))
        }
        None => (None, None, None),
    };
    let engine_journaling = record
        .as_ref()
        .map(|r| nanocode_code_mode_engine::CellJournaling {
            journal: r.journal.clone(),
            replay: plan.as_mut().map(|p| std::mem::take(&mut p.entries)),
            started_at_ms: r.started_at_ms,
        });
    let run = async {
        worker.start_cell(
            launch.id,
            &launch.source,
            launch.stored,
            launch.catalog,
            launch.prelude,
            engine_journaling,
            interrupt,
        )?;
        drive_cell(
            &mut worker,
            launch.id,
            &launch.context.call_id,
            launch.tools.as_ref(),
            &launch.context,
            &updates,
            started_at,
            record.clone(),
            plan,
            hold,
            launch.limits,
        )
        .await
    };
    let selected = nanocode_sync::select! {
        _ = &mut terminate => None,
        terminal = run => Some(terminal),
    };
    let terminal = match selected {
        Some(t) if phase_transition(&phase, CELL_CLAIMED) => t,
        selected => {
            let term_started = now();
            worker.terminate().await;
            record_elapsed("host.termination_ns", term_started);
            let stored = match selected {
                Some(Ok(CellTerminal::Completed(s) | CellTerminal::ScriptFailed(_, s))) => s,
                _ => worker.take_stored(),
            };
            Ok(CellTerminal::Terminated(stored))
        }
    };
    let (status, otel) = match &terminal {
        Ok(CellTerminal::Completed(_)) => ("completed", "OK"),
        Ok(CellTerminal::Terminated(_)) => ("cancelled", "ERROR"),
        _ => ("failed", "ERROR"),
    };
    Span::current().record("status", status);
    Span::current().record("otel.status_code", otel);
    let terminated = matches!(&terminal, Ok(CellTerminal::Terminated(_)));
    let healthy = matches!(
        &terminal,
        Ok(CellTerminal::Completed(_)
            | CellTerminal::ScriptFailed(_, _)
            | CellTerminal::Diverged(_))
    );
    if let Some(rec) = &record
        && matches!(
            &terminal,
            Ok(CellTerminal::Completed(_)
                | CellTerminal::ScriptFailed(_, _)
                | CellTerminal::Stopped(_))
        )
    {
        rec.update(|s| s.life = s.life.finished());
    }
    let (stored, update) = match terminal {
        Ok(CellTerminal::Completed(s)) => (Some(s), CellUpdate::Completed),
        Ok(CellTerminal::ScriptFailed(m, s)) => (Some(s), CellUpdate::ScriptFailed(m)),
        Ok(CellTerminal::Terminated(s)) => (Some(s), CellUpdate::Terminated),
        Ok(CellTerminal::Stopped(m)) => (Some(worker.take_stored()), CellUpdate::ScriptFailed(m)),
        Ok(CellTerminal::Diverged(m)) => {
            if let Some(rec) = &record {
                rec.update(|s| s.life = CellLife::Retired);
                rec.forget();
            }
            (None, CellUpdate::HostFailed(m))
        }
        Err(m) => (None, CellUpdate::HostFailed(m)),
    };
    if let Some(s) = stored {
        keep_stored(&launch.shared_stored, record.as_ref(), s).await;
    }
    let _ = updates.send(update);
    if healthy {
        if cfg!(target_family = "wasm")
            && let Some(mut displaced) = launch.host.put(worker)
        {
            displaced.terminate().await;
        }
    } else if !terminated {
        let term_started = now();
        worker.terminate().await;
        record_elapsed("host.termination_ns", term_started);
    }
    phase.store(CELL_CLOSED, Ordering::Release);
    launch.tools.cell_observed(&launch.context.call_id, true);
    record_elapsed("duration_ns", started_at);
}

async fn keep_stored(
    shared: &Arc<Atom<HashMap<String, Arc<RawValue>>>>,
    record: Option<&Arc<CellRecord>>,
    stored: HashMap<String, Arc<RawValue>>,
) {
    if stored.is_empty() {
        return;
    }
    shared.update(|s| s.extend(stored.iter().map(|(k, v)| (k.clone(), Arc::clone(v)))));
    if let Some(record) = record {
        record.save_stored(shared).await;
    }
}

async fn start_journaled_calls(
    pending_calls: &mut InOrder<CallFuture<'_>>,
    unstarted: &AtomicUsize,
    flushing: &mut Option<FlushFuture>,
) {
    std::future::poll_fn(|cx| {
        if flushing
            .as_mut()
            .is_some_and(|f| f.as_mut().poll(cx).is_ready())
        {
            *flushing = None;
        }
        while let std::task::Poll::Ready(Some(_)) = pending_calls.poll_ready(cx) {}
        if unstarted.load(Ordering::Acquire) == 0 {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
}

async fn journaled_call<F: Future<Output = CompletedNestedCall>>(
    journal: Option<Arc<CellRecord>>,
    call: Option<JournaledCall>,
    unstarted: Arc<AtomicUsize>,
    (gate, recorded_first): (Option<Arc<dyn CellGate>>, bool),
    execution: impl FnOnce(Option<String>) -> F,
) -> CompletedNestedCall {
    let mut refused = match &gate {
        Some(g) => g.gate().await.err(),
        None => None,
    };
    let (Some(journal), Some(call)) = (journal.filter(|r| r.persistence.is_some()), call) else {
        return execution(refused).await;
    };
    let recorded = journal.recorded(vec![call]).await;
    unstarted.fetch_sub(1, Ordering::AcqRel);
    if recorded_first
        && refused.is_none()
        && let Err(e) = recorded
    {
        refused = Some(e);
    }
    let mut completed = execution(refused).await;
    if completed.encoded.is_none() {
        completed.encoded = serde_json::to_string(&completed.call.structured_result).ok();
    }
    completed
}

#[allow(clippy::too_many_arguments)]
async fn execute_nested_call(
    tools: &dyn CodeModeToolset,
    id: u64,
    name: String,
    host: bool,
    input: Arc<Value>,
    context: &OwnedToolContext,
    cell_started_at: Instant,
    how: Nested,
    refused: Option<String>,
    (traced, queued_ns): (bool, u64),
) -> CompletedNestedCall {
    let started_at = now();
    let started_after_ns = ns_between(started_at, cell_started_at);
    let call_id = format!("{}/code-{id}", context.call_id);
    let mode = match how {
        Nested::Run => "run",
        Nested::Recover => "recover",
        Nested::Refuse(_) => "refuse",
    };
    let span = if traced {
        info_span!(
            target: "nanocode_code_mode", "code_mode.nested_call",
            otel.kind = "internal", otel.status_code = Empty,
            tool.name = name.as_str(), tool.call_id = call_id.as_str(),
            nested.mode = mode, started_after_ns, queued_ns,
            status = Empty, duration_ns = Empty,
        )
    } else {
        Span::none()
    };
    let nested_owned = OwnedToolContext {
        call_id: call_id.clone(),
        root_session_id: Some(context.as_context().root_session_id().to_owned()),
        cell_gate: None,
        deferred_output: true,
        ..context.clone()
    };
    let nested_ctx = nested_owned.as_context();
    let err_out = |code: &str, retryable: bool, text: String| {
        ToolOutput::error(text.clone()).with_structured_result(json!({
            "isError": true, "code": code, "retryable": retryable, "error": text,
        }))
    };
    let mut exec = async {
        if let Some(e) = refused {
            return err_out(
                UNRECORDED,
                true,
                format!("This call to {name} didn't run because its cell could not be recorded durably first: {e}"),
            );
        }
        match how {
            Nested::Recover => {
                let rec = match tools.recover_nested(&name, Value::clone(&input), nested_ctx) {
                    Some(f) => f.await,
                    None => None,
                };
                rec.unwrap_or_else(|| {
                    ToolOutput::error(replay::UNKNOWN_OUTCOME)
                        .with_structured_result(replay::unknown_outcome())
                })
            }
            Nested::Refuse(cap) => err_out(
                CALL_LIMIT,
                false,
                format!("This cell already called {name} {cap} times, so this call didn't run. Batch the work into fewer calls or split it across cells, or the cell is stopped."),
            ),
            Nested::Run if host => {
                caught(tools.execute_host_nested(&name, Value::clone(&input), nested_ctx)).await
            }
            Nested::Run => {
                caught(tools.execute_nested(&name, Value::clone(&input), nested_ctx)).await
            }
        }
    }
    .instrument(span.clone())
    .await;
    let duration_ns = elapsed_ns(started_at);
    record_span_outcome(&span, exec.success, started_at);
    let encoded = exec.structured_json().map(str::to_owned);
    let value = exec.take_structured_result();
    let process_trace = exec.process_trace().copied().map(Into::into);
    let receipts = exec.take_receipts();
    for r in &receipts {
        r.carried_by(None);
    }
    CompletedNestedCall {
        id,
        input,
        process_trace,
        receipts,
        encoded,
        call: NestedToolCall {
            call_id,
            name,
            input: Value::Null,
            output: exec.output,
            structured_result: value,
            success: exec.success,
            started_after_ns,
            duration_ns,
            metadata: exec.metadata,
            settled_after_script: false,
        },
    }
}

async fn caught(call: impl Future<Output = ToolOutput>) -> ToolOutput {
    std::panic::AssertUnwindSafe(call)
        .catch_unwind()
        .await
        .unwrap_or_else(|_| crate::embedded::tool_panicked())
}

fn failed_execution(started_at: Instant, message: &str) -> CodeModeExecution {
    CodeModeExecution::failed(elapsed(started_at).as_secs_f64(), message, Vec::new())
}

fn with_status(
    status: &str,
    wall_time: f64,
    mut content: Vec<ToolOutputContent>,
) -> ToolOutputBody {
    let header = format!("{status}\nWall time {wall_time:.1} seconds\nOutput:\n");
    if content.is_empty() {
        return ToolOutputBody::Text(header);
    }
    content.insert(0, ToolOutputContent::InputText { text: header });
    ToolOutputBody::Content(content)
}
