use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering},
    },
};

use nanocode_cell_journal::{JournalEntry, SharedJournal};
use nanocode_sync::{Atom, Inbox, OnceCell, OrdMap, Set, mpsc, oneshot, watch};
use nanocode_tool_contracts::CellGate;
use nanocode_trace::warn;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};

use crate::{
    embedded::{HostFuture, NestedToolCall},
    sim::{Mutation, mutated},
};

pub const CELL_JOURNAL_VERSION: u32 = 1;
pub const CELL_JOURNAL_DROPPED: u32 = 0;

pub(super) const UNKNOWN_OUTCOME: &str = "This nested call was running when its cell moved to another host; its outcome is unknown. Do not assume it did not run or automatically repeat it.";

const SAVING_STOPPED: &str = "the journal's saving task stopped";
const SAVE_FAILED: &str = "an earlier save of the cell's journal failed";

#[cfg(not(target_family = "wasm"))]
fn spawn_owner(
    future: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    nanocode_platform::Handle::try_current()
        .map_err(std::io::Error::other)?
        .spawn(future);
    Ok(())
}

#[cfg(target_family = "wasm")]
#[expect(
    clippy::unnecessary_wraps,
    reason = "replay shares the fallible owner spawn of the local cell runtime"
)]
fn spawn_owner(future: impl std::future::Future<Output = ()> + 'static) -> std::io::Result<()> {
    nanocode_platform::spawn_local(future);
    Ok(())
}

async fn answer<R>(mut reply: oneshot::Sender<R>, work: impl std::future::Future<Output = R>) {
    if reply.is_closed() {
        return;
    }
    let output = {
        let work = std::pin::pin!(work);
        let abandoned = std::pin::pin!(reply.closed());
        match nanocode_sync::future::select(work, abandoned).await {
            nanocode_sync::future::Either::Left((out, _)) => Some(out),
            nanocode_sync::future::Either::Right(_) => None,
        }
    };
    if let Some(output) = output {
        let _ = reply.send(output);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CellJournal {
    pub version: u32,
    pub cell_id: u64,
    pub session_id: String,
    pub origin_call_id: String,
    #[serde(default)]
    pub observer_call_id: Option<String>,
    #[serde(default)]
    pub observer_yield_ms: Option<u64>,
    #[serde(default)]
    pub observer_since_ms: Option<u64>,
    pub script: String,
    pub tools: Arc<[Value]>,
    #[serde(default)]
    pub stored: BTreeMap<String, Arc<RawValue>>,
    #[serde(default)]
    pub started_at_ms: Option<u64>,
    #[serde(default)]
    pub prelude: bool,
    pub yield_time_ms: u64,
    #[serde(default)]
    pub max_output_tokens: Option<usize>,
    #[serde(default)]
    pub content_returned: u64,
    pub entries: Vec<JournalEntry>,
    #[serde(default)]
    pub calls: Vec<JournaledCall>,
    #[serde(default)]
    pub finished: bool,
    #[serde(skip)]
    pub unloaded: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JournaledCall {
    pub id: u64,
    pub call_id: String,
    pub name: String,
    pub input: Value,
    #[serde(default)]
    pub host: bool,
    pub state: JournaledCallState,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum JournaledCallState {
    Queued,
    Running,
    Completed { encoded: String, success: bool },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CellJournalHeader {
    pub version: u32,
    pub origin_call_id: String,
    pub script: String,
    pub tools: Arc<[Value]>,
    #[serde(default)]
    pub stored: BTreeMap<String, Arc<RawValue>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default)]
    pub prelude: bool,
    pub yield_time_ms: u64,
    #[serde(default)]
    pub max_output_tokens: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CellJournalUpdate {
    pub session_id: String,
    pub cell_id: u64,
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<CellJournalHeader>,
    pub entries_from: usize,
    #[serde(default)]
    pub entries: Vec<JournalEntry>,
    #[serde(default)]
    pub calls: Vec<Arc<JournaledCall>>,
    #[serde(default)]
    pub observer_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observer_yield_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observer_since_ms: Option<u64>,
    #[serde(default)]
    pub content_returned: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub finished: bool,
}

pub trait CellJournalSink: Send + Sync + 'static {
    fn retains_all_dispatched_calls(&self) -> bool {
        false
    }

    fn save(&self, update: CellJournalUpdate) -> HostFuture<'static, Result<(), String>>;

    fn forget(&self, session_id: &str, cell_id: u64) -> HostFuture<'static, ()>;

    fn load(&self, _session_id: &str) -> HostFuture<'static, Result<Vec<CellJournal>, String>> {
        Box::pin(async {
            if mutated(Mutation::WriteOnlySinkClaimsEmpty) {
                return Ok(Vec::new());
            }
            Err("cell journal sink does not support listing".to_owned())
        })
    }

    fn load_for_recovery(
        &self,
        session_id: &str,
    ) -> HostFuture<'static, Result<(Vec<CellJournal>, bool), String>> {
        let complete = self.retains_all_dispatched_calls();
        let loading = self.load(session_id);
        Box::pin(async move { loading.await.map(|cells| (cells, complete)) })
    }

    fn load_cell(
        &self,
        session_id: &str,
        cell_id: u64,
    ) -> HostFuture<'static, Result<Option<CellJournal>, String>> {
        let loading = self.load(session_id);
        Box::pin(async move {
            Ok(loading
                .await?
                .into_iter()
                .find(|j| j.cell_id == cell_id && !j.unloaded))
        })
    }

    fn save_stored(
        &self,
        _session_id: &str,
        _stored: String,
    ) -> HostFuture<'static, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn load_stored(
        &self,
        _session_id: &str,
    ) -> HostFuture<'static, Result<Option<String>, String>> {
        Box::pin(async { Ok(None) })
    }
}

impl CellJournalHeader {
    #[must_use]
    pub const fn is_dropped(&self) -> bool {
        self.version == CELL_JOURNAL_DROPPED
    }
}

impl CellJournalUpdate {
    #[must_use]
    pub fn is_dropped(&self) -> bool {
        self.header
            .as_ref()
            .is_some_and(CellJournalHeader::is_dropped)
    }
}

impl CellJournal {
    #[must_use]
    pub const fn is_dropped(&self) -> bool {
        self.version == CELL_JOURNAL_DROPPED
    }

    fn from_header(session_id: String, cell_id: u64, h: CellJournalHeader) -> Self {
        Self {
            version: h.version,
            cell_id,
            session_id,
            origin_call_id: h.origin_call_id,
            observer_call_id: None,
            observer_yield_ms: None,
            observer_since_ms: None,
            script: h.script,
            tools: h.tools,
            stored: h.stored,
            started_at_ms: h.started_at_ms,
            prelude: h.prelude,
            yield_time_ms: h.yield_time_ms,
            max_output_tokens: h.max_output_tokens,
            content_returned: 0,
            entries: Vec::new(),
            calls: Vec::new(),
            finished: false,
            unloaded: false,
        }
    }

    #[must_use]
    pub fn fold(updates: impl IntoIterator<Item = CellJournalUpdate>) -> Option<Self> {
        let mut updates: Vec<_> = updates.into_iter().collect();
        updates.sort_by_key(|u| u.seq);
        let start = updates.iter().position(|u| u.header.is_some())?;
        let mut updates = updates.into_iter().skip(start);
        let mut first = updates.next()?;
        let header = first.header.take()?;
        let mut journal = Self::from_header(first.session_id.clone(), first.cell_id, header);
        if journal.is_dropped() && !mutated(Mutation::DroppedFoldsSuffix) {
            journal.observer_call_id = first.observer_call_id;
            return Some(journal);
        }
        let mut calls = BTreeMap::new();
        let mut seq = first.seq;
        for u in std::iter::once(first).chain(updates) {
            if u.seq != seq
                || u.cell_id != journal.cell_id
                || u.entries_from > journal.entries.len()
            {
                break;
            }
            seq = seq.saturating_add(1);
            let known = journal.entries.len() - u.entries_from;
            journal.entries.extend(u.entries.into_iter().skip(known));
            for c in u.calls {
                calls.insert(c.id, c);
            }
            if u.observer_call_id.is_some() {
                journal.observer_call_id = u.observer_call_id;
                journal.observer_yield_ms = u.observer_yield_ms;
            }
            if u.observer_since_ms.is_some() {
                journal.observer_since_ms = u.observer_since_ms;
            }
            journal.content_returned = journal.content_returned.max(u.content_returned);
            journal.finished |= u.finished;
        }
        let delivered: HashSet<u64> = journal
            .entries
            .iter()
            .filter_map(|e| match e {
                JournalEntry::Result { id, .. } => Some(*id),
                _ => None,
            })
            .collect();
        for entry in &journal.entries {
            if let JournalEntry::Call {
                id,
                name,
                input,
                host,
            } = entry
                && !delivered.contains(id)
            {
                calls.entry(*id).or_insert_with(|| {
                    Arc::new(JournaledCall {
                        id: *id,
                        call_id: format!("{}/code-{id}", journal.origin_call_id),
                        name: name.clone(),
                        input: input.clone(),
                        host: *host,
                        state: JournaledCallState::Queued,
                    })
                });
            }
        }
        journal.calls = calls
            .into_values()
            .filter(|c| !delivered.contains(&c.id))
            .map(Arc::unwrap_or_clone)
            .collect();
        Some(journal)
    }

    fn held_bytes(&self) -> usize {
        let whole = json_bytes(self);
        if !mutated(Mutation::HeldSkipsTools) {
            return whole;
        }
        let tools = json_bytes(&self.tools);
        assert!(
            tools <= whole,
            "a journal's tools are part of its serialized form"
        );
        whole - tools
    }

    pub fn unknown_calls(&self) -> impl Iterator<Item = &JournaledCall> {
        self.calls
            .iter()
            .filter(|c| matches!(c.state, JournaledCallState::Running))
    }

    pub(super) fn stored_values(&self) -> HashMap<String, Arc<RawValue>> {
        self.stored
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect()
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CellJournalState {
    pub cells: usize,
    pub held: usize,
    pub running_calls: usize,
    pub replayable: bool,
}

impl CellJournalState {
    #[must_use]
    pub const fn settled(&self) -> bool {
        self.replayable && self.held == self.cells && self.running_calls == 0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CellHold {
    None,
    Wait,
    Replay,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MovedCells {
    pub turn: String,
    pub run: u32,
    pub cells: Vec<CellJournal>,
}

#[derive(Clone, Default)]
pub struct CellJournals(Arc<Journals>);

type RestoreGate = (watch::Receiver<bool>, Arc<AtomicUsize>);
type Saved = Result<(), String>;
type SavingJobs = mpsc::UnboundedSender<(SavingJob, Option<oneshot::Sender<Saved>>)>;
type StoredJob = (
    Arc<CellRecord>,
    Arc<Atom<HashMap<String, Arc<RawValue>>>>,
    oneshot::Sender<Saved>,
);
type StoredJobs = mpsc::UnboundedSender<StoredJob>;

#[derive(Default)]
struct Journals {
    cells: Atom<Vec<Weak<CellRecord>>>,
    held: Atom<Set<String>>,
    restored: Atom<HashMap<String, Arc<Restored>>>,
    pending: Atom<HashMap<String, RestoreGate>>,
    finished: Atom<Vec<RetiredCell>>,
    dormant: Atom<Vec<(Arc<CellJournal>, Arc<Restored>)>>,
    loading: Atom<OrdMap<String, watch::Sender<bool>>>,
    loaded: Atom<Set<String>>,
    listed: Atom<Set<String>>,
    calls: Atom<Set<(String, String)>>,
    next_cells: Atom<OrdMap<String, u64>>,
    preempted: Atom<Set<String>>,
    stored: Atom<HashMap<String, HashMap<String, Arc<RawValue>>>>,
    saving_stored: Arc<OnceCell<StoredJobs>>,
    sink: Option<Arc<dyn CellJournalSink>>,
}

pub(super) struct Persistence {
    sink: Arc<dyn CellJournalSink>,
    saving: OnceCell<SavingJobs>,
    saving_stored: Arc<OnceCell<StoredJobs>>,
    queued: Inbox<Arc<JournaledCall>>,
    origin: Origin,
    journals: CellJournals,
}

#[derive(Clone, Copy)]
enum Origin {
    Fresh,
    Restored,
    Finished,
}

struct Loading(CellJournals, String);

impl Drop for Loading {
    fn drop(&mut self) {
        if let Some(done) = self.0.0.loading.update(|l| l.remove(self.1.as_str())) {
            done.send_replace(true);
        }
    }
}

#[derive(Clone)]
struct RetiredCell {
    session_id: String,
    cell_id: u64,
    sink: Arc<dyn CellJournalSink>,
    saving: Option<SavingJobs>,
}

impl RetiredCell {
    async fn forget_now(&self) {
        if let Some(jobs) = &self.saving {
            let (reply, stopped) = oneshot::channel();
            if jobs.send((SavingJob::Stop, Some(reply))).is_err()
                || !stopped.await.is_ok_and(|r| r.is_ok())
            {
                unsaved(self.cell_id, &SAVING_STOPPED);
            }
        }
        self.sink.forget(&self.session_id, self.cell_id).await;
    }
}

enum SavingJob {
    Persist(Arc<CellRecord>, Vec<(u64, u8)>),
    Finish(Arc<CellRecord>),
    Drop(Arc<CellRecord>),
    Stop,
}

impl Persistence {
    const fn restored(&self) -> bool {
        !matches!(self.origin, Origin::Fresh)
    }

    fn jobs(&self) -> std::io::Result<&SavingJobs> {
        if let Some(jobs) = self.saving.get() {
            return Ok(jobs);
        }
        let _ = self.saving.set(start_saving(self.origin)?);
        Ok(self.saving.get().expect("saving task set"))
    }

    fn queue(&self, job: SavingJob) -> std::io::Result<()> {
        self.jobs()?
            .send((job, None))
            .map_err(|_| std::io::Error::other(SAVING_STOPPED))
    }

    async fn save(&self, job: SavingJob) -> std::io::Result<Saved> {
        let (reply, saved) = oneshot::channel();
        self.jobs()?
            .send((job, Some(reply)))
            .map_err(|_| std::io::Error::other(SAVING_STOPPED))?;
        saved
            .await
            .map_err(|_| std::io::Error::other(SAVING_STOPPED))
    }

    async fn save_stored(
        &self,
        record: Arc<CellRecord>,
        stored: Arc<Atom<HashMap<String, Arc<RawValue>>>>,
    ) -> Saved {
        let jobs = self
            .saving_stored
            .get_or_try_init(|| std::future::ready(start_saving_stored()))
            .await
            .map_err(|e| e.to_string())?;
        let (reply, saved) = oneshot::channel();
        jobs.send((record, stored, reply))
            .map_err(|_| SAVING_STOPPED.to_owned())?;
        saved.await.map_err(|_| SAVING_STOPPED.to_owned())?
    }
}

fn start_saving(origin: Origin) -> std::io::Result<SavingJobs> {
    let (jobs, mut received) = mpsc::unbounded_channel();
    spawn_owner(async move {
        let mut saving = match origin {
            Origin::Fresh | Origin::Restored => Saving::Unsaved,
            Origin::Finished => Saving::Stopped,
        };
        while let Some((job, reply)) = received.recv().await {
            let saving = &mut saving;
            let work = async move {
                match job {
                    SavingJob::Persist(rec, started) => rec.save(saving, &started).await,
                    SavingJob::Finish(rec) => {
                        rec.save_finished(saving).await;
                        Ok(())
                    }
                    SavingJob::Drop(rec) => {
                        rec.discard(saving).await;
                        Ok(())
                    }
                    SavingJob::Stop => {
                        *saving = Saving::Stopped;
                        Ok(())
                    }
                }
            };
            match reply {
                Some(r) => answer(r, work).await,
                None => drop(work.await),
            }
        }
    })?;
    Ok(jobs)
}

fn start_saving_stored() -> std::io::Result<StoredJobs> {
    let (jobs, mut received) = mpsc::unbounded_channel::<StoredJob>();
    spawn_owner(async move {
        while let Some((record, stored, reply)) = received.recv().await {
            answer(reply, async move { record.write_stored(&stored).await }).await;
        }
    })?;
    Ok(jobs)
}

#[derive(Clone, Default, Eq, PartialEq)]
struct Observed {
    call_id: Option<String>,
    yield_ms: Option<u64>,
    since_ms: Option<u64>,
    content_returned: u64,
}

enum Saving {
    Unsaved,
    Saved {
        persisted: usize,
        next_seq: u64,
        calls: OrdMap<u64, u8>,
        observed: Observed,
    },
    Dropped(Option<String>),
    Unmarked,
    Stopped,
    Failed(Option<String>),
}

impl Saving {
    fn is_stale(&self, restored: bool, observer: &Option<String>) -> bool {
        match self {
            Self::Saved { .. } | Self::Unmarked => true,
            Self::Unsaved => restored,
            Self::Dropped(obs) | Self::Failed(obs) => obs != observer,
            Self::Stopped => false,
        }
    }
}

const fn call_mark(state: &JournaledCallState) -> u8 {
    match state {
        JournaledCallState::Queued => 0,
        JournaledCallState::Running => 1,
        JournaledCallState::Completed { .. } => 2,
    }
}

#[must_use]
pub struct PendingRestore {
    journals: CellJournals,
    session_id: String,
    ready: watch::Sender<bool>,
    waiting: Arc<AtomicUsize>,
}

impl PendingRestore {
    #[must_use]
    pub fn waiting(&self) -> usize {
        self.waiting.load(Ordering::Acquire)
    }

    pub fn restore(
        self,
        cells: Vec<CellJournal>,
        fallback: Option<String>,
        outcomes: HashMap<String, (Value, bool)>,
    ) {
        self.journals
            .restore(&self.session_id, cells, fallback, outcomes);
    }
}

impl Drop for PendingRestore {
    fn drop(&mut self) {
        let mine = self.ready.subscribe();
        self.journals.0.pending.update(|p| {
            if p.get(&self.session_id)
                .is_some_and(|(w, _)| w.same_channel(&mine))
            {
                p.remove(&self.session_id);
            }
        });
        self.ready.send_replace(true);
    }
}

#[derive(Clone)]
pub(super) struct Restored {
    pub(super) cells: Vec<CellJournal>,
    pub(super) fallback: Option<String>,
    pub(super) outcomes: HashMap<String, (Value, bool)>,
}

impl Restored {
    fn held_bytes(&self) -> usize {
        self.cells
            .iter()
            .map(CellJournal::held_bytes)
            .sum::<usize>()
            + self.fallback.as_ref().map_or(0, String::len)
            + self
                .outcomes
                .iter()
                .map(|(id, (v, _))| id.len() + json_bytes(v))
                .sum::<usize>()
    }
}

struct Counted(usize);

impl std::io::Write for Counted {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_bytes(value: &impl Serialize) -> usize {
    let mut counted = Counted(0);
    serde_json::to_writer(&mut counted, value).expect("a held journal serializes");
    counted.0
}

fn take_where<T: Clone>(atom: &Atom<Vec<T>>, pred: impl Fn(&T) -> bool) -> Vec<T> {
    atom.update(|items| {
        let (taken, kept) = std::mem::take(items).into_iter().partition(&pred);
        *items = kept;
        taken
    })
}

impl CellJournals {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_sink(sink: Arc<dyn CellJournalSink>) -> Self {
        Self(Arc::new(Journals {
            sink: Some(sink),
            ..Journals::default()
        }))
    }

    #[must_use]
    pub fn held_bytes(&self) -> usize {
        let mut counted = HashSet::new();
        let restored: usize = self.0.restored.read(|m| {
            m.iter()
                .map(|(id, r)| {
                    counted.insert(Arc::as_ptr(r));
                    id.len() + r.held_bytes()
                })
                .sum()
        });
        let dormant: usize = self.0.dormant.read(|list| {
            list.iter()
                .map(|(j, r)| {
                    j.held_bytes() + usize::from(counted.insert(Arc::as_ptr(r))) * r.held_bytes()
                })
                .sum()
        });
        let stored: usize = self.0.stored.read(|m| {
            m.iter()
                .map(|(id, vals)| {
                    id.len()
                        + vals
                            .iter()
                            .map(|(k, v)| k.len() + v.get().len())
                            .sum::<usize>()
                })
                .sum()
        });
        restored + dormant + stored
    }

    pub(super) fn persistence(&self) -> Option<Persistence> {
        self.0.sink.as_ref().map(|sink| Persistence {
            sink: Arc::clone(sink),
            saving: OnceCell::new(),
            saving_stored: Arc::clone(&self.0.saving_stored),
            queued: Inbox::default(),
            origin: Origin::Fresh,
            journals: self.clone(),
        })
    }

    pub(super) fn restored_persistence(&self, finished: bool) -> Option<Persistence> {
        let origin = if finished {
            Origin::Finished
        } else {
            Origin::Restored
        };
        self.persistence().map(|p| Persistence { origin, ..p })
    }

    fn seen(&self, session_id: &str, cell_id: u64) {
        let next = cell_id.saturating_add(1);
        self.0.next_cells.update(|cells| {
            if cells.get(session_id).is_none_or(|k| *k < next) {
                cells.insert(session_id.to_owned(), next);
            }
        });
    }

    pub(super) fn reserve_cell_id(&self, session_id: &str, floor: u64) -> u64 {
        self.0.next_cells.update(|cells| {
            let id = cells.get(session_id).copied().unwrap_or(0).max(floor);
            cells.insert(session_id.to_owned(), id.saturating_add(1));
            id
        })
    }

    pub(super) fn retire_dropped(&self, journal: &CellJournal) {
        if let Some(sink) = &self.0.sink {
            self.retire(RetiredCell {
                session_id: journal.session_id.clone(),
                cell_id: journal.cell_id,
                sink: Arc::clone(sink),
                saving: None,
            });
        }
    }

    fn retire(&self, retired: RetiredCell) {
        self.0.finished.update(|fin| {
            if !fin
                .iter()
                .any(|c| c.cell_id == retired.cell_id && c.session_id == retired.session_id)
            {
                fin.push(retired.clone());
            }
        });
    }

    pub(super) async fn finished(&self, record: &Arc<CellRecord>) {
        let replaying = record.update(|s| {
            let rep = s.life.replaying();
            s.life = CellLife::Retired;
            rep
        });
        let Some(p) = record.persistence.as_ref().filter(|_| !record.ungated()) else {
            return;
        };
        if mutated(Mutation::FinishedKeepsCell) {
            std::mem::forget(Arc::clone(record));
        }
        self.retire(record.retired(p));
        let job = if replaying {
            SavingJob::Drop(Arc::clone(record))
        } else {
            SavingJob::Finish(Arc::clone(record))
        };
        if let Err(error) = p.save(job).await {
            record.unfinished(&error);
        }
    }

    pub(super) async fn release_finished(&self, session_id: &str) {
        self.forget_finished(session_id).await;
        let dormant = take_where(&self.0.dormant, |(j, _)| j.session_id == session_id);
        if let Some(sink) = &self.0.sink {
            for (j, _) in dormant {
                sink.forget(&j.session_id, j.cell_id).await;
            }
        }
    }

    pub(super) fn forget_finished(&self, session_id: &str) -> HostFuture<'static, ()> {
        let late = mutated(Mutation::BeginTurnDrainsLate);
        let taken = (!late).then(|| take_where(&self.0.finished, |r| r.session_id == session_id));
        let journals = self.clone();
        let sid = session_id.to_owned();
        Box::pin(async move {
            let cells =
                taken.unwrap_or_else(|| take_where(&journals.0.finished, |r| r.session_id == sid));
            for cell in cells {
                cell.forget_now().await;
            }
        })
    }

    pub(super) async fn load(&self, session_id: &str) {
        let Some(sink) = &self.0.sink else {
            return;
        };
        while !self.0.loaded.read(|l| l.contains(session_id)) {
            let done = watch::channel(false).0;
            let loader = self.0.loading.update(|loading| {
                let existing = loading.get(session_id).cloned();
                if existing.is_none() {
                    loading.insert(session_id.to_owned(), done.clone());
                }
                existing
            });
            match loader {
                None => {
                    let _loading = Loading(self.clone(), session_id.to_owned());
                    if !self.0.loaded.read(|l| l.contains(session_id)) {
                        self.load_now(sink, session_id).await;
                        self.0.loaded.update(|l| l.insert(session_id.to_owned()));
                    }
                }
                Some(_) if mutated(Mutation::ConcurrentLoadSkipsWait) => return,
                Some(loader) => drop(loader.subscribe().wait_for(|loaded| *loaded).await),
            }
        }
    }

    async fn load_now(&self, sink: &Arc<dyn CellJournalSink>, session_id: &str) {
        match sink.load_for_recovery(session_id).await {
            Ok((cells, complete)) => {
                if complete {
                    self.0.calls.update(|calls| {
                        for c in &cells {
                            calls.insert((c.session_id.clone(), c.origin_call_id.clone()));
                            if let Some(obs) = &c.observer_call_id {
                                calls.insert((c.session_id.clone(), obs.clone()));
                            }
                        }
                    });
                    self.0.listed.update(|l| l.insert(session_id.to_owned()));
                }
                self.restore(session_id, cells, None, HashMap::new());
            }
            Err(error) => warn!(
                target: "nanocode_code_mode", %error,
                "stored Code Mode cell journals could not be loaded"
            ),
        }
        let stored = sink.load_stored(session_id).await.and_then(|s| {
            s.map_or_else(
                || Ok(HashMap::new()),
                |s| {
                    serde_json::from_str::<HashMap<String, Box<RawValue>>>(&s)
                        .map_err(|e| e.to_string())
                },
            )
        });
        match stored {
            Ok(s) if s.is_empty() => {}
            Ok(s) => {
                let s: HashMap<_, _> = s.into_iter().map(|(k, v)| (k, Arc::from(v))).collect();
                self.0.stored.update(|m| {
                    m.insert(session_id.to_owned(), s.clone());
                });
            }
            Err(error) => warn!(
                target: "nanocode_code_mode", %error,
                "stored Code Mode values could not be loaded"
            ),
        }
    }

    pub(super) fn take_stored(&self, session_id: &str) -> Option<HashMap<String, Arc<RawValue>>> {
        self.0.stored.try_update(|s| s.remove(session_id))
    }

    pub(super) async fn discard_restored(&self, session_id: &str) {
        let Some(restored) = self.take_restored(session_id) else {
            return;
        };
        if let Some(sink) = &self.0.sink {
            for j in restored.cells {
                sink.forget(&j.session_id, j.cell_id).await;
            }
        }
    }

    pub(super) fn keep_dormant(&self, journal: CellJournal, restored: &Arc<Restored>) {
        let j = Arc::new(journal);
        self.0
            .dormant
            .update(|d| d.push((Arc::clone(&j), Arc::clone(restored))));
    }

    pub(super) async fn whole(&self, journal: Arc<CellJournal>) -> Option<CellJournal> {
        if !journal.unloaded {
            return Some(Arc::unwrap_or_clone(journal));
        }
        let sink = self.0.sink.as_ref()?;
        match sink.load_cell(&journal.session_id, journal.cell_id).await {
            Ok(Some(whole)) => {
                assert!(
                    !whole.unloaded,
                    "a sink loads a cell it was asked for whole"
                );
                Some(whole)
            }
            Ok(None) => None,
            Err(error) => {
                warn!(
                    target: "nanocode_code_mode", cell_id = journal.cell_id, %error,
                    "a finished Code Mode cell's journal could not be loaded to revive it"
                );
                None
            }
        }
    }

    pub(super) fn take_dormant(
        &self,
        session_id: &str,
        call_id: &str,
    ) -> Option<(Arc<CellJournal>, Arc<Restored>)> {
        self.0.dormant.update(|d| {
            let idx = d.iter().position(|(j, _)| {
                j.session_id == session_id
                    && (j.origin_call_id == call_id
                        || j.observer_call_id.as_deref() == Some(call_id))
            })?;
            Some(d.swap_remove(idx))
        })
    }

    pub(super) fn never_recorded(&self, session_id: &str, call_id: &str) -> bool {
        self.0.listed.read(|l| l.contains(session_id))
            && !self
                .0
                .calls
                .read(|c| c.contains(&(session_id.to_owned(), call_id.to_owned())))
    }

    pub(super) fn register(&self, record: &Arc<CellRecord>) {
        if self
            .0
            .sink
            .as_ref()
            .is_some_and(|s| s.retains_all_dispatched_calls())
        {
            self.0
                .calls
                .update(|c| c.insert((record.session_id.clone(), record.origin_call_id.clone())));
        } else {
            self.0.listed.update(|l| l.remove(&record.session_id));
        }
        let weak = Arc::downgrade(record);
        self.0.cells.update(|cells| {
            cells.retain(|c| c.strong_count() > 0);
            cells.push(Weak::clone(&weak));
        });
    }

    pub fn preempt_recovery(&self, session_id: &str) {
        self.0.preempted.update(|p| p.insert(session_id.to_owned()));
    }

    #[must_use]
    pub fn preempts_recovery(&self, session_id: &str) -> bool {
        self.0.preempted.read(|p| p.contains(session_id))
    }

    #[must_use]
    pub fn holding(&self, session_id: &str) -> bool {
        self.0.held.read(|h| h.contains(session_id))
    }

    fn live(&self, session_id: &str) -> Vec<Arc<CellRecord>> {
        self.0.cells.read(|cells| {
            cells
                .iter()
                .filter_map(Weak::upgrade)
                .filter(|r| r.session_id == session_id && r.status(|s| s.life != CellLife::Retired))
                .collect()
        })
    }

    fn set_hold(&self, session_id: &str, hold: bool) {
        self.0.held.update(|h| {
            if hold {
                h.insert(session_id.to_owned());
            } else {
                h.remove(session_id);
            }
        });
        for rec in self.live(session_id) {
            rec.hold.send_replace(hold);
        }
    }

    pub fn hold(&self, session_id: &str) {
        self.set_hold(session_id, true);
    }

    pub fn release(&self, session_id: &str) {
        self.set_hold(session_id, false);
    }

    #[must_use]
    pub fn state(&self, session_id: &str) -> CellJournalState {
        let mut state = CellJournalState {
            replayable: true,
            ..CellJournalState::default()
        };
        for rec in self.live(session_id) {
            let overflowed = rec.journal.overflowed();
            rec.status(|s| {
                state.cells += 1;
                state.held += usize::from(s.life.settled());
                state.running_calls += s
                    .calls
                    .values()
                    .filter(|c| matches!(c.state, JournaledCallState::Running))
                    .count();
                state.replayable &= !s.unsupported && !overflowed;
            });
        }
        state
    }

    #[must_use]
    pub fn journals(&self, session_id: &str) -> Option<Vec<CellJournal>> {
        let mut journals = self
            .live(session_id)
            .iter()
            .map(|r| r.snapshot_when(CellLife::settled))
            .collect::<Option<Vec<_>>>()?;
        journals.sort_by_key(|j| j.cell_id);
        Some(journals)
    }

    #[must_use]
    pub fn live_journals(&self, session_id: &str) -> Vec<CellJournal> {
        let mut journals: Vec<_> = self
            .live(session_id)
            .iter()
            .filter_map(|r| r.snapshot_when(|l| !l.replaying()))
            .collect();
        journals.sort_by_key(|j| j.cell_id);
        journals
    }

    pub fn restore(
        &self,
        session_id: &str,
        cells: Vec<CellJournal>,
        fallback: Option<String>,
        outcomes: HashMap<String, (Value, bool)>,
    ) {
        if cells.is_empty() {
            return;
        }
        for j in &cells {
            self.seen(&j.session_id, j.cell_id);
        }
        let restored = Arc::new(Restored {
            cells,
            fallback,
            outcomes,
        });
        self.0.restored.update(|m| {
            m.insert(session_id.to_owned(), Arc::clone(&restored));
        });
    }

    pub fn restore_sessions(&self, sessions: impl IntoIterator<Item = (String, Vec<CellJournal>)>) {
        let restored: Vec<_> = sessions
            .into_iter()
            .filter(|(_, cells)| !cells.is_empty())
            .map(|(sid, cells)| {
                for j in &cells {
                    self.seen(&j.session_id, j.cell_id);
                }
                (
                    sid,
                    Arc::new(Restored {
                        cells,
                        fallback: None,
                        outcomes: HashMap::new(),
                    }),
                )
            })
            .collect();
        if !restored.is_empty() {
            self.0.restored.update(|m| {
                m.extend(restored.iter().map(|(id, r)| (id.clone(), Arc::clone(r))));
            });
        }
    }

    pub fn expect_restore(&self, session_id: &str) -> PendingRestore {
        let (ready, rx) = watch::channel(false);
        let waiting = Arc::new(AtomicUsize::new(0));
        self.0.pending.update(|p| {
            p.insert(session_id.to_owned(), (rx.clone(), Arc::clone(&waiting)));
        });
        PendingRestore {
            journals: self.clone(),
            session_id: session_id.to_owned(),
            ready,
            waiting,
        }
    }

    #[must_use]
    pub fn restore_pending(&self, session_id: &str) -> bool {
        self.0.pending.read(|p| p.contains_key(session_id))
    }

    pub async fn await_restore(&self, session_id: &str) {
        let Some((mut rx, waiting)) = self.0.pending.read(|p| p.get(session_id).cloned()) else {
            return;
        };
        waiting.fetch_add(1, Ordering::AcqRel);
        drop(rx.wait_for(|ready| *ready).await);
    }

    #[must_use]
    pub fn has_restored(&self, session_id: &str) -> bool {
        self.0.restored.read(|m| m.contains_key(session_id))
    }

    #[must_use]
    pub fn hold_for_handoff(&self, session_id: &str, replayable: bool, forced: bool) -> CellHold {
        let state = self.state(session_id);
        if !replayable || state.cells == 0 || !state.replayable {
            self.release_held(session_id);
            return CellHold::None;
        }
        if !self.holding(session_id) {
            self.hold(session_id);
        }
        if self.state(session_id).settled() {
            CellHold::Replay
        } else if forced {
            CellHold::None
        } else {
            CellHold::Wait
        }
    }

    pub fn release_held(&self, session_id: &str) {
        if self.holding(session_id) {
            self.release(session_id);
        }
    }

    #[must_use]
    pub fn moved(&self, session_id: &str, request_id: &str, run: u32) -> MovedCells {
        MovedCells {
            turn: request_id.to_owned(),
            run,
            cells: self.journals(session_id).unwrap_or_default(),
        }
    }

    pub fn restore_moved(
        &self,
        session_id: &str,
        moved: MovedCells,
        request_id: &str,
        run: u32,
        fallback: Option<String>,
        outcome: impl Fn(&JournaledCall) -> Option<(Value, bool)>,
    ) -> usize {
        if moved.turn != request_id
            || moved.run.checked_add(1) != Some(run)
            || moved.cells.is_empty()
        {
            return 0;
        }
        let outcomes = moved
            .cells
            .iter()
            .flat_map(CellJournal::unknown_calls)
            .filter_map(|c| Some((c.call_id.clone(), outcome(c)?)))
            .collect();
        let count = moved.cells.len();
        self.restore(session_id, moved.cells, fallback, outcomes);
        count
    }

    pub(super) fn take_restored(&self, session_id: &str) -> Option<Restored> {
        self.0
            .restored
            .try_update(|m| m.remove(session_id))
            .map(Arc::unwrap_or_clone)
    }
}

fn journal_tools(tools: &Arc<[Arc<Value>]>) -> Arc<[Value]> {
    type Encoded = (Weak<[Arc<Value>]>, Weak<[Value]>);
    static LIVE: std::sync::LazyLock<Atom<Vec<Encoded>>> =
        std::sync::LazyLock::new(Default::default);
    if let Some(encoded) = LIVE.read(|live| {
        live.iter().find_map(|(s, e)| {
            s.upgrade()
                .filter(|s| Arc::ptr_eq(s, tools))
                .and_then(|_| e.upgrade())
        })
    }) {
        return encoded;
    }
    let encoded: Arc<[Value]> = tools.iter().map(|t| Value::clone(t)).collect();
    let entry = (Arc::downgrade(tools), Arc::downgrade(&encoded));
    LIVE.update(|live| {
        live.retain(|(s, e)| s.strong_count() > 0 && e.strong_count() > 0);
        live.push(entry.clone());
    });
    encoded
}

pub(super) struct CellRecord {
    pub(super) cell_id: u64,
    pub(super) session_id: String,
    pub(super) origin_call_id: String,
    pub(super) script: String,
    pub(super) tools: Arc<[Arc<Value>]>,
    pub(super) stored: HashMap<String, Arc<RawValue>>,
    pub(super) started_at_ms: Option<u64>,
    pub(super) prelude: bool,
    pub(super) yield_time_ms: u64,
    pub(super) max_output_tokens: Option<usize>,
    pub(super) journal: SharedJournal,
    pub(super) status: Atom<CellStatus>,
    pub(super) hold: watch::Sender<bool>,
    pub(super) persistence: Option<Persistence>,
    pub(super) gate: Option<Arc<dyn CellGate>>,
}

#[derive(Clone)]
pub(super) struct CellStatus {
    pub(super) observer_call_id: Option<String>,
    pub(super) observer_yield_ms: Option<u64>,
    pub(super) observer_since_ms: Option<u64>,
    pub(super) life: CellLife,
    pub(super) unsupported: bool,
    pub(super) content_returned: u64,
    pub(super) calls: OrdMap<u64, Arc<JournaledCall>>,
}

impl CellStatus {
    pub(super) const fn new(life: CellLife) -> Self {
        Self {
            observer_call_id: None,
            observer_yield_ms: None,
            observer_since_ms: None,
            life,
            unsupported: false,
            content_returned: 0,
            calls: OrdMap::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CellLife {
    Active { replaying: bool, held: bool },
    Finished,
    Retired,
}

impl CellLife {
    pub(super) const fn started(replaying: bool) -> Self {
        Self::Active {
            replaying,
            held: false,
        }
    }

    pub(super) const fn holding(self, held: bool) -> Self {
        match self {
            Self::Active { replaying, .. } => Self::Active { replaying, held },
            ended => ended,
        }
    }

    pub(super) const fn replayed(self) -> Self {
        match self {
            Self::Active { held, .. } => Self::Active {
                replaying: false,
                held,
            },
            ended => ended,
        }
    }

    pub(super) const fn finished(self) -> Self {
        match self {
            Self::Active { .. } => Self::Finished,
            ended => ended,
        }
    }

    pub(super) const fn replaying(self) -> bool {
        matches!(
            self,
            Self::Active {
                replaying: true,
                ..
            }
        )
    }

    pub(super) const fn settled(self) -> bool {
        matches!(self, Self::Active { held: true, .. } | Self::Finished)
    }
}

pub(super) struct ReplayPlan {
    pub(super) completed: Vec<NestedToolCall>,
    pub(super) entries: Vec<JournalEntry>,
    pub(super) calls: Vec<JournaledCall>,
    pub(super) fallback: Option<String>,
    pub(super) outcomes: HashMap<String, (Value, bool)>,
    pub(super) content_returned: u64,
}

impl ReplayPlan {
    pub(super) fn outcome(&self, call: &JournaledCall) -> (String, bool) {
        match &call.state {
            JournaledCallState::Completed { encoded, success } => (encoded.clone(), *success),
            JournaledCallState::Running | JournaledCallState::Queued => {
                let (v, ok) = self
                    .outcomes
                    .get(&call.call_id)
                    .cloned()
                    .unwrap_or_else(|| (unknown_outcome(), false));
                (v.to_string(), ok)
            }
        }
    }

    pub(super) fn divergence(&self, cell_id: u64, reason: &str) -> String {
        divergence_text(self.fallback.as_deref(), cell_id, reason)
    }
}

fn unsaved(cell_id: u64, error: &dyn std::fmt::Display) {
    warn!(
        target: "nanocode_code_mode", cell_id, %error,
        "a Code Mode cell journal could not be saved, so the cell cannot be resumed after a restart"
    );
}

pub(super) fn wall_ms() -> u64 {
    nanocode_platform::system_time()
        .duration_since(nanocode_platform::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

pub(super) fn unknown_outcome() -> Value {
    json!({
        "error": UNKNOWN_OUTCOME,
        "code": "CODE_MODE_CALL_INTERRUPTED",
        "outcome": "unknown",
    })
}

pub(super) fn divergence_text(fallback: Option<&str>, cell_id: u64, reason: &str) -> String {
    fallback.map_or_else(
        || {
            format!(
                "This cell moved to another host and could not be resumed ({reason}), so it stopped and its outcome is unknown: nested calls it made may have run. Cell {cell_id} no longer exists: don't wait on it again."
            )
        },
        str::to_owned,
    )
}

impl CellRecord {
    pub(super) fn status<R>(&self, read: impl FnOnce(&CellStatus) -> R) -> R {
        self.status.read(read)
    }

    pub(super) fn update<R>(&self, change: impl FnMut(&mut CellStatus) -> R) -> R {
        self.status.update(change)
    }

    fn ungated(&self) -> bool {
        self.gate.as_ref().is_some_and(|g| !g.gated())
    }

    fn retired(&self, p: &Persistence) -> RetiredCell {
        RetiredCell {
            session_id: self.session_id.clone(),
            cell_id: self.cell_id,
            sink: Arc::clone(&p.sink),
            saving: p.saving.get().cloned(),
        }
    }

    async fn gate(&self) -> Saved {
        match &self.gate {
            Some(g) => g.gate().await,
            None => Ok(()),
        }
    }

    pub(super) async fn secure(self: &Arc<Self>) {
        if let Err(error) = self.gate().await {
            unsaved(self.cell_id, &error);
        }
        let _: Saved = self.recorded(Vec::new()).await;
    }

    pub(super) async fn persist(self: &Arc<Self>, calls: Vec<JournaledCall>) {
        let _: Saved = self.recorded(calls).await;
    }

    pub(super) async fn recorded(self: &Arc<Self>, calls: Vec<JournaledCall>) -> Saved {
        let Some(p) = &self.persistence else {
            return Ok(());
        };
        if self.ungated() {
            return Ok(());
        }
        let started = calls.iter().map(|c| (c.id, call_mark(&c.state))).collect();
        for c in calls {
            p.queued.push(Arc::new(c));
        }
        p.save(SavingJob::Persist(Arc::clone(self), started))
            .await
            .unwrap_or_else(|e| {
                unsaved(self.cell_id, &e);
                Err(e.to_string())
            })
    }

    pub(super) fn queue_persist(self: &Arc<Self>) {
        if let Some(p) = &self.persistence
            && let Err(e) = p.queue(SavingJob::Persist(Arc::clone(self), Vec::new()))
        {
            unsaved(self.cell_id, &e);
        }
    }

    fn observer(&self) -> Option<String> {
        self.status(|s| s.observer_call_id.clone())
    }

    fn observed(&self) -> Observed {
        self.status(|s| Observed {
            call_id: s.observer_call_id.clone(),
            yield_ms: s.observer_yield_ms,
            since_ms: s.observer_since_ms,
            content_returned: s.content_returned,
        })
    }

    pub(super) fn register_observer(&self) {
        if let Some(p) = &self.persistence
            && let Some(obs) = self.observer()
        {
            p.journals
                .0
                .calls
                .update(|c| c.insert((self.session_id.clone(), obs.clone())));
        }
    }

    fn header(&self) -> CellJournalHeader {
        CellJournalHeader {
            version: CELL_JOURNAL_VERSION,
            origin_call_id: self.origin_call_id.clone(),
            script: self.script.clone(),
            tools: journal_tools(&self.tools),
            stored: self
                .stored
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect(),
            started_at_ms: self.started_at_ms,
            prelude: self.prelude,
            yield_time_ms: self.yield_time_ms,
            max_output_tokens: self.max_output_tokens,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_update(
        &self,
        seq: u64,
        header: Option<CellJournalHeader>,
        entries_from: usize,
        entries: Vec<JournalEntry>,
        calls: Vec<Arc<JournaledCall>>,
        observed: Observed,
        finished: bool,
    ) -> CellJournalUpdate {
        CellJournalUpdate {
            session_id: self.session_id.clone(),
            cell_id: self.cell_id,
            seq,
            header,
            entries_from,
            entries,
            calls,
            observer_call_id: observed.call_id,
            observer_yield_ms: observed.yield_ms,
            observer_since_ms: observed.since_ms,
            content_returned: observed.content_returned,
            finished,
        }
    }

    async fn mark(&self, observer_call_id: Option<String>) -> Saved {
        let Some(p) = &self.persistence else {
            return Ok(());
        };
        let version = if mutated(Mutation::DroppedReplayable) {
            CELL_JOURNAL_VERSION
        } else {
            CELL_JOURNAL_DROPPED
        };
        let update = self.make_update(
            0,
            Some(CellJournalHeader {
                version,
                origin_call_id: self.origin_call_id.clone(),
                script: String::new(),
                tools: Arc::from([]),
                stored: BTreeMap::new(),
                started_at_ms: None,
                prelude: false,
                yield_time_ms: 0,
                max_output_tokens: None,
            }),
            0,
            Vec::new(),
            Vec::new(),
            Observed {
                call_id: observer_call_id,
                ..Observed::default()
            },
            false,
        );
        p.sink.save(update).await
    }

    async fn save(&self, saving: &mut Saving, started: &[(u64, u8)]) -> Saved {
        let Some(p) = &self.persistence else {
            return Ok(());
        };
        if self.ungated() || self.status(|s| s.life.replaying()) {
            return Ok(());
        }
        if let Saving::Saved { calls: saved, .. } = &*saving
            && !started.is_empty()
            && started
                .iter()
                .all(|(id, m)| saved.get(id).is_some_and(|s| s >= m))
        {
            return Ok(());
        }
        let mut latest: BTreeMap<u64, Arc<JournaledCall>> = match saving {
            Saving::Unsaved => {
                self.status(|s| s.calls.iter().map(|(id, c)| (*id, Arc::clone(c))).collect())
            }
            _ => BTreeMap::new(),
        };
        for c in p.queued.drain() {
            if latest
                .get(&c.id)
                .is_none_or(|q| call_mark(&q.state) <= call_mark(&c.state))
            {
                latest.insert(c.id, c);
            }
        }
        let calls: Vec<_> = latest.into_values().collect();
        match &*saving {
            Saving::Stopped if mutated(Mutation::StoppedSaveAllowsCall) => return Ok(()),
            Saving::Stopped => return Err(SAVING_STOPPED.to_owned()),
            Saving::Failed(obs) if *obs == self.observer() => return Err(SAVE_FAILED.to_owned()),
            Saving::Failed(_) | Saving::Unmarked => {
                let skip =
                    matches!(*saving, Saving::Unmarked) && mutated(Mutation::UnmarkedSkipsMarker);
                if !skip {
                    let obs = self.observer();
                    *saving = match self.mark(obs.clone()).await {
                        Ok(()) => Saving::Failed(obs),
                        Err(_) => Saving::Unmarked,
                    };
                }
                return Err(SAVE_FAILED.to_owned());
            }
            Saving::Dropped(obs) => {
                return if *obs == self.observer() {
                    Ok(())
                } else {
                    self.drop_journal(saving).await
                };
            }
            Saving::Unsaved | Saving::Saved { .. } => {}
        }
        let (from, seq) = match &*saving {
            Saving::Saved {
                persisted,
                next_seq,
                ..
            } => (*persisted, *next_seq),
            _ => (0, 0),
        };
        let Some(entries) = self.journal.entries_from(from) else {
            if mutated(Mutation::OverflowForgets) {
                *saving = Saving::Stopped;
                p.sink.forget(&self.session_id, self.cell_id).await;
                return Ok(());
            }
            return self.drop_journal(saving).await;
        };
        let observed = self.observed();
        let mut marks = match saving {
            Saving::Saved {
                calls: saved,
                observed: prev,
                ..
            } => {
                let unchanged = entries.is_empty()
                    && prev == &observed
                    && calls
                        .iter()
                        .all(|c| saved.get(&c.id) == Some(&call_mark(&c.state)));
                if unchanged {
                    return Ok(());
                }
                saved.clone()
            }
            _ => OrdMap::new(),
        };
        marks.extend(calls.iter().map(|c| (c.id, call_mark(&c.state))));
        let header = matches!(*saving, Saving::Unsaved).then(|| self.header());
        let persisted = from + entries.len();
        let update = self.make_update(seq, header, from, entries, calls, observed.clone(), false);
        match p.sink.save(update).await {
            Ok(()) => {
                *saving = Saving::Saved {
                    persisted,
                    next_seq: seq + 1,
                    calls: marks,
                    observed,
                };
                Ok(())
            }
            Err(error) => {
                unsaved(self.cell_id, &error);
                let obs = self.observer();
                if mutated(Mutation::FailedSaveForgets) {
                    *saving = Saving::Failed(obs);
                    p.sink.forget(&self.session_id, self.cell_id).await;
                } else {
                    *saving = Saving::Unmarked;
                    if self.mark(obs.clone()).await.is_ok() {
                        *saving = Saving::Failed(obs);
                    }
                }
                Err(error)
            }
        }
    }

    async fn drop_journal(&self, saving: &mut Saving) -> Saved {
        let obs = self.observer();
        match self.mark(obs.clone()).await {
            Ok(()) => {
                *saving = Saving::Dropped(obs);
                Ok(())
            }
            Err(error) => {
                unsaved(self.cell_id, &error);
                *saving = Saving::Unmarked;
                Err(error)
            }
        }
    }

    async fn discard(&self, saving: &mut Saving) {
        let Some(p) = &self.persistence else {
            return;
        };
        let obs = self.observer();
        if !saving.is_stale(p.restored(), &obs) {
            *saving = Saving::Stopped;
            return;
        }
        if mutated(Mutation::AbandonForgetsJournal) {
            *saving = Saving::Stopped;
            p.sink.forget(&self.session_id, self.cell_id).await;
            return;
        }
        *saving = Saving::Unmarked;
        match self.mark(obs).await {
            Ok(()) => *saving = Saving::Stopped,
            Err(error) => unsaved(self.cell_id, &error),
        }
    }

    pub(super) async fn save_stored(
        self: &Arc<Self>,
        stored: &Arc<Atom<HashMap<String, Arc<RawValue>>>>,
    ) {
        let Some(p) = &self.persistence else {
            return;
        };
        let saved = match self.gate().await {
            Ok(()) => p.save_stored(Arc::clone(self), Arc::clone(stored)).await,
            Err(e) => Err(e),
        };
        if let Err(error) = saved {
            warn!(
                target: "nanocode_code_mode", cell_id = self.cell_id, %error,
                "Code Mode stored values could not be saved, so load() after a restart reads the values saved before"
            );
        }
    }

    async fn write_stored(&self, stored: &Atom<HashMap<String, Arc<RawValue>>>) -> Saved {
        let Some(p) = &self.persistence else {
            return Ok(());
        };
        let values = stored.get();
        let ordered: BTreeMap<_, _> = values.iter().map(|(k, v)| (k.as_str(), &**v)).collect();
        let encoded = serde_json::to_string(&ordered).map_err(|e| e.to_string())?;
        p.sink.save_stored(&self.session_id, encoded).await
    }

    pub(super) fn journal(&self, id: u64) {
        if let Some(p) = &self.persistence
            && let Some(call) = self.status(|s| s.calls.get(&id).cloned())
        {
            p.queued.push(call);
        }
    }

    pub(super) async fn flush(self: &Arc<Self>) {
        self.persist(Vec::new()).await;
    }

    fn unfinished(&self, error: &dyn std::fmt::Display) {
        warn!(
            target: "nanocode_code_mode", cell_id = self.cell_id, %error,
            "a finished Code Mode cell's journal could not be marked finished"
        );
    }

    async fn save_finished(&self, saving: &mut Saving) {
        let Some(p) = &self.persistence else {
            return;
        };
        let obs = self.observer();
        let dropped = matches!(*saving, Saving::Dropped(_));
        if !saving.is_stale(p.restored(), &obs) {
            if dropped {
                *saving = Saving::Stopped;
            }
            return;
        }
        let fin_update = match saving {
            Saving::Saved {
                persisted,
                next_seq,
                observed,
                ..
            } => Some((*persisted, *next_seq, None, observed.clone())),
            Saving::Unsaved if p.restored() => Some((0, 0, Some(self.header()), self.observed())),
            _ => None,
        }
        .and_then(|(from, seq, header, observed)| {
            let entries = self.journal.entries_from(from)?;
            Some(self.make_update(seq, header, from, entries, Vec::new(), observed, true))
        });
        if let Some(update) = fin_update {
            match p.sink.save(update).await {
                Ok(()) => {
                    *saving = Saving::Stopped;
                    return;
                }
                Err(error) => self.unfinished(&error),
            }
        }
        match self.mark(obs).await {
            Ok(()) => *saving = Saving::Stopped,
            Err(error) => {
                self.unfinished(&error);
                *saving = if dropped {
                    Saving::Stopped
                } else {
                    Saving::Unmarked
                };
            }
        }
    }

    pub(super) fn forget(self: &Arc<Self>) -> Option<CellJournals> {
        let p = self.persistence.as_ref()?;
        if let Err(e) = p.queue(SavingJob::Drop(Arc::clone(self))) {
            unsaved(self.cell_id, &e);
        }
        if !p.restored() && self.ungated() {
            return None;
        }
        p.journals.retire(self.retired(p));
        Some(p.journals.clone())
    }

    fn snapshot_when(&self, ready: impl FnOnce(CellLife) -> bool) -> Option<CellJournal> {
        let entries = self.journal.entries()?;
        let status = self.status.get();
        if status.unsupported || !ready(status.life) {
            return None;
        }
        let mut journal =
            CellJournal::from_header(self.session_id.clone(), self.cell_id, self.header());
        journal.observer_call_id = status.observer_call_id.clone();
        journal.observer_yield_ms = status.observer_yield_ms;
        journal.observer_since_ms = status.observer_since_ms;
        journal.content_returned = status.content_returned;
        journal.entries = entries;
        journal.calls = status
            .calls
            .values()
            .map(|c| JournaledCall::clone(c))
            .collect();
        Some(journal)
    }
}
