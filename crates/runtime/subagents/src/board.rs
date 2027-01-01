use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt::Write as _,
    future::Future,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicIsize, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

use nanocode_board::sim::{Mutation, mutated};
use nanocode_board::{
    Applied, Board,
    BoardError::{self, Rejected},
    Change, ClaimId, EventId, Fold, NewTask, Op, Outcome, Phase,
    Rejection::{Exists, NotHolder, Terminal},
    Retain, TaskId, Write,
    access::{Identity, Verifier},
    brief::BriefPolicy,
    retain::Holding,
    tasks::Terms,
};
use nanocode_dispatch::{Agent, Budgets, Intent, IntentState, Policy, Role};
use nanocode_dispatcher::{BRIEF, Dispatcher, Pool, agent_name};
use nanocode_sync::{
    Atom, Slot,
    future::{AbortHandle, abortable},
    mpsc, oneshot, watch,
};
use nanocode_turnlog::LogHost;

use crate::Registry;
pub use crate::coordination::{BoardAgents, Coordination, ReadFuture};
use crate::model::{AgentId, AgentStatus, AgentUpdate, MessageSender};
use crate::pool::{Ended, PoolClock, SubagentPool};

type Res<T> = Result<T, String>;
type ResFut<'a, T> = ReadFuture<'a, Res<T>>;
type Letter = Box<dyn for<'a> FnOnce(&'a mut Inner) -> ReadFuture<'a, ()> + Send>;

pub const LEASE_MS: u64 = 1 << 30;
pub const MAX_WORKER_BOARDS: usize = 8;
pub const PRINCIPAL: &str = "nanocode:subagents";
pub const SETTLED_MAX: usize = 1_024;
pub const ENTRIES_MAX: usize = 4_096;
pub const DISPATCH_LABEL: &str = "dispatch";
pub const DISPATCH_ROLE: &str = "subagent";
pub const DISPATCH_POLL_MS: u64 = 5_000;
pub const DISPATCH_POSTER: &str = "poster";
const DISPATCH_LEASE_MS: u64 = 10 * 60 * 1_000;
const DISPATCH_IDLE_RETIRE_MS: u64 = 5 * 60 * 1_000;
const KEPT_LABELS: [&str; 3] = ["root", "session", "agent"];
const AUDITOR: &str = "auditor";
const STOPPED: &str = "the board coordination task stopped";

pub const fn bounded() -> Retain {
    Retain {
        settled: SETTLED_MAX,
        entries: ENTRIES_MAX,
        only: None,
        events: 0,
        gone: 0,
        label_events: None,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoardStats {
    pub posts: u64,
    pub claims: u64,
    pub reclaims: u64,
    pub takeovers: u64,
    pub finishes: u64,
    pub finish_replays: u64,
    pub reuses: u64,
    pub replies: u64,
    pub steers: u64,
    pub delivered: u64,
    pub unheard: u64,
    pub missed: u64,
    pub cancels: u64,
    pub fenced: u64,
    pub late: u64,
    pub deferred: u64,
}

impl BoardStats {
    pub const fn add(&mut self, o: &Self) {
        self.posts += o.posts;
        self.claims += o.claims;
        self.reclaims += o.reclaims;
        self.takeovers += o.takeovers;
        self.finishes += o.finishes;
        self.finish_replays += o.finish_replays;
        self.reuses += o.reuses;
        self.replies += o.replies;
        self.steers += o.steers;
        self.delivered += o.delivered;
        self.unheard += o.unheard;
        self.missed += o.missed;
        self.cancels += o.cancels;
        self.fenced += o.fenced;
        self.late += o.late;
        self.deferred += o.deferred;
    }
}

struct Named;
impl Verifier for Named {
    fn verify(&self, cred: &str) -> Option<String> {
        Some(cred.to_owned())
    }
}

pub fn profile_of(s: &str) -> String {
    if !s.is_empty()
        && !s.starts_with("x-")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        return s.to_owned();
    }
    let mut hex = String::from("x-");
    for b in s.bytes() {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}
pub fn worker_of(s: &str) -> String {
    format!("{PRINCIPAL}+{}", profile_of(s))
}
fn identity(profile: Option<&str>) -> Res<Identity> {
    let owner = Identity::verify(&Named, PRINCIPAL).map_err(|d| format!("{d:?}"))?;
    match profile {
        Some(p) => owner.profile(p).map_err(|d| format!("{d:?}")),
        None => Ok(owner),
    }
}
fn task_of(s: &str, k: u64) -> TaskId {
    TaskId(format!("{s}/{k}"))
}
fn task_attempt(id: &TaskId, s: &str) -> Option<u64> {
    id.0.strip_prefix(s)?.strip_prefix('/')?.parse().ok()
}
fn keyed_write(by: Option<String>, key: String, at_ms: u64, op: Op) -> Write {
    Write {
        by,
        key: Some(key),
        at_ms,
        op,
    }
}
fn session_task(root: &str, s: &str, a: AgentId, parent: &TaskId, k: u64, spec: &str) -> NewTask {
    let labels = BTreeMap::from([
        ("session".into(), s.to_owned()),
        ("root".into(), root.to_owned()),
        ("agent".into(), a.to_string()),
    ]);
    NewTask {
        id: task_of(s, k),
        parent: Some(parent.clone()),
        spec: spec.to_owned(),
        labels,
        needs: Vec::new(),
        terms: Terms::default(),
    }
}

fn fold_phase(f: &Fold, id: &TaskId) -> Option<(Phase, u64)> {
    f.task(id)
        .map(|t| (t.phase.clone(), t.attempts))
        .or_else(|| {
            f.gone(id).then(|| {
                (
                    Phase::Done {
                        result: String::new(),
                        worker: None,
                    },
                    0,
                )
            })
        })
}

fn latest_claim(f: &Fold, id: &TaskId, w: &str) -> Option<(ClaimId, bool)> {
    f.entries().iter().rev().find_map(|e| match &e.change {
        Change::Claimed {
            claim,
            took_over,
            worker,
            ..
        } if e.task == *id && worker == w => Some((claim.clone(), took_over.is_some())),
        _ => None,
    })
}

fn finished(phase: &Phase) -> Res<Option<AgentStatus>> {
    match phase {
        Phase::Done { result, .. } => serde_json::from_str(result)
            .map(|output| Some(AgentStatus::Completed { output }))
            .map_err(|e| format!("board result {result:?} is not JSON: {e}")),
        Phase::Failed { .. } if mutated(Mutation::SubagentFailuresUnread) => Ok(None),
        Phase::Failed { error, .. } => Ok(Some(AgentStatus::Failed {
            error: error.clone(),
        })),
        Phase::Cancelled { .. } => Ok(Some(AgentStatus::Closed)),
        _ => Ok(None),
    }
}

async fn open(
    host: &Arc<dyn LogHost>,
    scope: &str,
    profile: Option<&str>,
    retain: Option<&Retain>,
) -> Res<Option<Board>> {
    let fold = retain.map_or_else(Fold::new, |r| {
        let mut f = Fold::retaining(r.clone());
        f.keep_labels(&KEPT_LABELS);
        f
    });
    let opening = Board::open_into(Arc::clone(host), scope, identity(profile)?, fold);
    let opened = if mutated(Mutation::BoardPolledOnce) && profile != Some(AUDITOR) {
        let mut fut = std::pin::pin!(opening);
        let mut cx = Context::from_waker(Waker::noop());
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(res) => res,
            Poll::Pending => return Ok(None),
        }
    } else {
        opening.await
    };
    opened.map(Some).map_err(|e| e.to_string())
}

async fn open_plain(host: &Arc<dyn LogHost>, scope: &str, profile: Option<&str>) -> Res<Board> {
    let b = Board::open(Arc::clone(host), scope, identity(profile)?).await;
    b.map_err(|e| format!("open {scope}: {e}"))
}

async fn ensure_chartered(b: &mut Board, at: u64) -> Result<(), BoardError> {
    if b.fold().access().owner().is_none() {
        match b.charter(at).await {
            Ok(_) | Err(Rejected(Exists)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
fn spawn_bg(fut: impl Future<Output = ()> + Send + 'static) -> bool {
    nanocode_platform::Handle::try_current()
        .map(|rt| {
            rt.spawn(fut);
        })
        .is_ok()
}
#[cfg(target_family = "wasm")]
fn spawn_bg(fut: impl Future<Output = ()> + 'static) -> bool {
    nanocode_platform::spawn_local(fut);
    true
}

struct Session {
    parent: TaskId,
    k: u64,
    claim: Option<ClaimId>,
    heard: Option<u64>,
    boundaries: u64,
    sends: Vec<u64>,
    last_output: Option<Option<String>>,
}
impl Session {
    fn new(parent: TaskId, k: u64) -> Self {
        Self {
            parent,
            k,
            claim: None,
            heard: None,
            boundaries: 0,
            sends: Vec::new(),
            last_output: None,
        }
    }
    fn task(&self, s: &str) -> TaskId {
        task_of(s, self.k)
    }
}

struct Held {
    session: String,
    task: TaskId,
    key: String,
    write: Write,
    last: Option<String>,
}

struct Inner {
    host: Arc<dyn LogHost>,
    scope: String,
    retain: Option<Retain>,
    clock: u64,
    dispatcher: Option<Board>,
    workers: BTreeMap<String, Board>,
    opened: VecDeque<String>,
    sessions: BTreeMap<String, Session>,
    agents: BTreeMap<(String, AgentId), String>,
    roots: BTreeSet<String>,
    stats: BoardStats,
    errors: Vec<String>,
    changes: watch::Sender<u64>,
    brief: Option<BriefPolicy>,
    hosts: Arc<Hosts>,
    held: Option<Held>,
}

struct Desk {
    inner: Inner,
    letters: mpsc::UnboundedReceiver<Letter>,
}

struct Post {
    desk: Slot<Desk>,
    driving: AtomicBool,
    pending: AtomicIsize,
}

struct Driver {
    post: Arc<Post>,
    desk: Option<Desk>,
    driving: bool,
}

impl Driver {
    async fn drive(mut self) {
        loop {
            let d = self.desk.insert(
                self.post
                    .desk
                    .take()
                    .expect("only the post's one driver takes its desk"),
            );
            while let Ok(letter) = d.letters.try_recv() {
                self.post.pending.fetch_sub(1, Ordering::SeqCst);
                letter(&mut d.inner).await;
            }
            d.inner.settle().await;
            self.release();
            if self.post.pending.load(Ordering::SeqCst) <= 0
                || self.post.driving.swap(true, Ordering::SeqCst)
            {
                return;
            }
            self.driving = true;
        }
    }
    fn release(&mut self) {
        if let Some(d) = self.desk.take() {
            assert!(
                self.post.desk.put(d).is_none(),
                "the post's desk has one home"
            );
        }
        self.driving = false;
        self.post.driving.store(false, Ordering::SeqCst);
    }
}
impl Drop for Driver {
    fn drop(&mut self) {
        if self.driving {
            self.release();
        }
    }
}

pub struct BoardCoordination {
    hosts: Arc<Hosts>,
    post: Arc<Post>,
    letters: mpsc::UnboundedSender<Letter>,
    changes: watch::Sender<u64>,
}

impl BoardCoordination {
    pub fn dispatching(&self, dispatching: Option<Dispatching>) {
        self.hosts.dispatching.set(dispatching);
        self.hosts.stop_all();
    }
    pub fn hosting(&self) -> Vec<String> {
        self.hosts.hosted.read(|h| h.keys().cloned().collect())
    }
    pub async fn hosted(&self, root: &str) -> Res<Option<HostedView>> {
        self.hosts.view(root).await
    }
    pub async fn post_dispatch(&self, root: &str, task: NewTask) -> Res<()> {
        self.hosts.post(root, task).await
    }
    pub fn new(host: Arc<dyn LogHost>, scope: &str) -> Arc<Self> {
        Self::retaining(host, scope, Some(bounded()))
    }

    pub fn retaining(host: Arc<dyn LogHost>, scope: &str, retain: Option<Retain>) -> Arc<Self> {
        let changes = watch::Sender::new(0);
        let (letters, received) = mpsc::unbounded_channel();
        let hosts = Arc::new(Hosts::new(Arc::clone(&host), scope));
        let inner = Inner {
            host,
            scope: scope.to_owned(),
            retain,
            clock: 0,
            dispatcher: None,
            workers: BTreeMap::new(),
            opened: VecDeque::new(),
            sessions: BTreeMap::new(),
            agents: BTreeMap::new(),
            roots: BTreeSet::new(),
            stats: BoardStats::default(),
            errors: Vec::new(),
            changes: changes.clone(),
            brief: None,
            hosts: Arc::clone(&hosts),
            held: None,
        };
        let post = Post {
            driving: AtomicBool::new(false),
            pending: AtomicIsize::new(0),
            desk: Slot::new(Some(Desk {
                inner,
                letters: received,
            })),
        };
        Arc::new(Self {
            hosts,
            changes,
            letters,
            post: Arc::new(post),
        })
    }

    fn send(&self, letter: Letter) -> Option<Driver> {
        if self.letters.send(letter).is_err() {
            return None;
        }
        self.post.pending.fetch_add(1, Ordering::SeqCst);
        if self.post.driving.swap(true, Ordering::SeqCst) {
            return None;
        }
        Self::spawn(Driver {
            post: Arc::clone(&self.post),
            desk: None,
            driving: true,
        })
    }

    #[cfg(not(target_family = "wasm"))]
    fn spawn(driver: Driver) -> Option<Driver> {
        let Ok(rt) = nanocode_platform::Handle::try_current() else {
            return Some(driver);
        };
        rt.spawn(driver.drive());
        None
    }
    #[cfg(target_family = "wasm")]
    fn spawn(driver: Driver) -> Option<Driver> {
        nanocode_platform::spawn_local(driver.drive());
        None
    }

    async fn call<R: Send + 'static>(
        &self,
        job: impl for<'a> FnOnce(&'a mut Inner) -> ReadFuture<'a, R> + Send + 'static,
    ) -> Option<R> {
        let (tx, rx) = oneshot::channel();
        let driver = self.send(Box::new(move |i| {
            Box::pin(async move {
                i.settle().await;
                drop(tx.send(job(i).await));
            })
        }));
        if let Some(d) = driver {
            d.drive().await;
        }
        rx.await.ok()
    }

    async fn read_or<R: Send + 'static>(
        &self,
        default: R,
        f: impl FnOnce(&Inner) -> R + Send + 'static,
    ) -> R {
        self.call(|i| Box::pin(async move { f(i) }))
            .await
            .unwrap_or(default)
    }
    fn call_res<'a, R: Send + 'static>(
        &'a self,
        f: impl for<'b> FnOnce(&'b mut Inner) -> ResFut<'b, R> + Send + 'static,
    ) -> ResFut<'a, R> {
        Box::pin(async move {
            self.call(f)
                .await
                .unwrap_or_else(|| Err(STOPPED.to_owned()))
        })
    }
    fn send_change(
        &self,
        f: impl for<'a> FnOnce(&'a mut Inner) -> ReadFuture<'a, ()> + Send + 'static,
    ) {
        drop(self.send(Box::new(move |i| {
            Box::pin(async move {
                f(i).await;
                i.changes.send_modify(|r| *r += 1);
            })
        })));
    }

    pub fn set_brief(&self, policy: Option<BriefPolicy>) {
        self.send(Box::new(move |i| {
            Box::pin(async move {
                i.brief = policy;
            })
        }));
    }
    pub fn steer<'a>(&'a self, root: &'a str, id: AgentId, body: String) -> ResFut<'a, ()> {
        let root = root.to_owned();
        self.call_res(move |i| Box::pin(async move { i.steer(&root, id, body).await }))
    }
    pub async fn open_workers(&self) -> usize {
        self.read_or(0, |i| i.workers.len()).await
    }
    pub async fn holding(&self) -> Option<Holding> {
        self.read_or(None, |i| i.dispatcher.as_ref().map(|b| b.fold().holding()))
            .await
    }
    pub async fn stats(&self) -> BoardStats {
        self.read_or(BoardStats::default(), |i| i.stats.clone())
            .await
    }
    pub async fn errors(&self) -> Vec<String> {
        self.read_or(vec![STOPPED.to_owned()], |i| i.errors.clone())
            .await
    }
    pub async fn terminal_after(&self, cursor: u64) -> (Vec<(TaskId, Phase)>, u64) {
        let r = self.call(move |i| Box::pin(i.terminal_after(cursor))).await;
        r.unwrap_or((Vec::new(), cursor))
    }
    pub async fn children(&self, parent: &str) -> Vec<String> {
        let p = parent.to_owned();
        let r = self
            .call(move |i| Box::pin(async move { i.children(&p).await }))
            .await;
        r.unwrap_or_default()
    }
    pub async fn audit(&self) -> Res<BoardStats> {
        self.call_res(|i| Box::pin(i.audit())).await
    }
}

impl Inner {
    const fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }
    fn fail(&mut self, error: String) {
        if self.errors.len() < 16 {
            self.errors.push(error);
        }
    }
    fn task_id(&self, s: &str) -> Option<TaskId> {
        self.sessions.get(s).map(|st| st.task(s))
    }
    async fn fresh_dispatcher(&mut self) -> Option<&mut Board> {
        let b = self.dispatcher_board().await?;
        let _ = b.catch_up().await;
        Some(b)
    }

    async fn terminal_after(&mut self, cursor: u64) -> (Vec<(TaskId, Phase)>, u64) {
        let Some(b) = self.fresh_dispatcher().await else {
            return (Vec::new(), cursor);
        };
        let f = b.fold();
        let entries = f
            .entries()
            .iter()
            .filter(|e| e.seq > cursor && e.change.terminal());
        let term: Vec<_> = entries
            .filter_map(|e| f.task(&e.task).map(|t| (e.task.clone(), t.phase.clone())))
            .collect();
        (term, f.next().saturating_sub(1))
    }

    async fn children(&mut self, parent: &str) -> Vec<String> {
        let Some(b) = self.fresh_dispatcher().await else {
            return Vec::new();
        };
        let (prefix, root) = (format!("{parent}/"), TaskId(format!("root:{parent}")));
        let it = b.fold().tasks().iter();
        let it = it.filter(|(id, t)| {
            id.0.ends_with("/1")
                && t.spec
                    .parent
                    .as_ref()
                    .is_some_and(|u| u.0.starts_with(&prefix) || *u == root)
        });
        it.filter_map(|(_, t)| t.spec.labels.get("session").cloned())
            .collect()
    }

    async fn agents(&mut self, root: &str) -> Res<BoardAgents> {
        let b = self.dispatcher_board().await;
        let b = b.ok_or("the subagent board is not open")?;
        let c = b.catch_up().await;
        c.map_err(|e| format!("the subagent board did not refresh: {e}"))?;
        let f = b.fold();
        let mut latest = BTreeMap::<AgentId, (u64, &Phase)>::new();
        for (id, t) in f.tasks() {
            if t.spec.labels.get("root").map(String::as_str) != Some(root) {
                continue;
            }
            let Some(a) = t.spec.labels.get("agent") else {
                continue;
            };
            let agent = a
                .parse()
                .map(AgentId::new)
                .map_err(|e| format!("board task {id} has agent label {a:?}: {e}"))?;
            let (_, k) =
                id.0.rsplit_once('/')
                    .ok_or_else(|| format!("board task {id} has no attempt number"))?;
            let k: u64 = k
                .parse()
                .map_err(|e| format!("board task {id} has attempt {k:?}: {e}"))?;
            if latest.get(&agent).is_none_or(|(seen, _)| *seen < k) {
                latest.insert(agent, (k, &t.phase));
            }
        }
        let evicted = f
            .evicted_tasks()
            .filter(|(_, t)| t.labels.get("root").map(String::as_str) == Some(root));
        let evicted = evicted
            .filter_map(|(_, t)| t.labels.get("agent")?.parse().ok().map(AgentId::new))
            .filter(|a| !latest.contains_key(a));
        let evicted: BTreeSet<_> = evicted.collect();
        let mut out: BoardAgents = latest
            .into_iter()
            .map(|(a, (_, p))| Ok((a, finished(p)?)))
            .collect::<Res<_>>()?;
        out.extend(evicted.into_iter().map(|a| (a, Some(AgentStatus::Closed))));
        Ok(out)
    }

    async fn brief_text(&mut self, s: &str) -> Res<Option<String>> {
        let Some(policy) = self.brief else {
            return Ok(None);
        };
        let task = self
            .task_id(s)
            .ok_or_else(|| format!("subagent brief: session {s} has no board task"))?;
        let b = self.dispatcher_board().await;
        let b = b.ok_or("subagent brief: the board is not open")?;
        let c = b.catch_up().await;
        c.map_err(|e| format!("subagent brief: board refresh: {e}"))?;
        let res = b.fold().brief(&task, &policy);
        res.map(|b| Some(b.text))
            .map_err(|e| format!("subagent brief for {}: {e:?}", task.0))
    }

    async fn steer(&mut self, root: &str, id: AgentId, body: String) -> Res<()> {
        let s = self.session_of(root, id).await;
        let s = s.ok_or_else(|| format!("steer: agent {id} has no board session"))?;
        let task = self
            .task_id(&s)
            .ok_or_else(|| format!("steer: session {s} has no board task"))?;
        let at = self.tick();
        let b = self.dispatcher_board().await;
        let b = b.ok_or("steer: the board is not open")?;
        b.steer(at, task.clone(), body)
            .await
            .map_err(|e| format!("steer {task}: {e}"))?;
        if let Some(st) = self.sessions.get_mut(&s) {
            st.sends.push(st.boundaries);
        }
        Ok(())
    }

    async fn boundary(&mut self, s: &str) -> Res<Vec<String>> {
        let Some((task, claim, heard)) = self.sessions.get_mut(s).and_then(|st| {
            let c = st.claim.clone()?;
            let h = (!mutated(Mutation::SteersTakenMidTurn))
                .then_some(st.heard)
                .flatten();
            st.boundaries += 1;
            Some((st.task(s), c, h))
        }) else {
            return Ok(Vec::new());
        };
        if mutated(Mutation::SteersNeverDelivered) {
            return Ok(Vec::new());
        }
        let at = self.tick();
        let b = self.worker(s).await;
        let b = b.ok_or_else(|| format!("steers for {task}: the worker board is not open"))?;
        let steers = b.boundary(at, &task, &claim, heard).await.map_err(|e| {
            let err = format!("steers for {task}: {e}");
            self.fail(err.clone());
            err
        })?;
        if let Some(st) = self.sessions.get_mut(s) {
            st.heard = steers.last().map(|x| x.seq);
            let n = steers.len().min(st.sends.len());
            st.sends.drain(..n);
        }
        self.stats.delivered += steers.len() as u64;
        Ok(steers.into_iter().map(|x| x.body).collect())
    }

    async fn heed_heard(&mut self, s: &str) -> Res<()> {
        let Some((task, claim, mut upto)) = self
            .sessions
            .get(s)
            .and_then(|st| Some((st.task(s), st.claim.clone()?, st.heard)))
        else {
            return Ok(());
        };
        let at = self.tick();
        let b = self.worker(s).await;
        let b = b.ok_or_else(|| format!("heed {task}: the worker board is not open"))?;
        let mut unheard = 0;
        loop {
            let steers = b.boundary(at, &task, &claim, upto.take()).await;
            let steers = steers.map_err(|e| format!("heed {task}: {e}"))?;
            let Some(last) = steers.last() else {
                break;
            };
            upto = Some(last.seq);
            unheard += steers.len();
        }
        self.stats.unheard += unheard as u64;
        if let Some(st) = self.sessions.get_mut(s) {
            st.heard = None;
            let n = unheard.min(st.sends.len());
            let missed = st.sends.drain(..n).filter(|x| *x < st.boundaries).count();
            self.stats.missed += missed as u64;
        }
        Ok(())
    }

    async fn audit(&self) -> Res<BoardStats> {
        if let Some(e) = self.errors.first() {
            return Err(format!("board coordination error: {e}"));
        }
        let b = open(&self.host, &self.scope, Some(AUDITOR), None).await;
        let b = b.map_err(|e| format!("board audit open: {e}"))?;
        let b = b.ok_or("board audit open is pending")?;
        let f = b.fold();
        if f.access().owner() != Some(PRINCIPAL) && !f.tasks().is_empty() {
            return Err(format!("board owner is {:?}", f.access().owner()));
        }
        for e in f.entries() {
            if let Change::Claimed { worker, .. } = &e.change {
                let s = f.task(&e.task).and_then(|t| t.spec.labels.get("session"));
                if s.map(|s| worker_of(s)).as_ref() != Some(worker) {
                    return Err(format!(
                        "board claim of {} by {worker}, which is not its session {s:?}",
                        e.task
                    ));
                }
            }
        }
        for (id, t) in f.tasks() {
            if let Some(p) = &t.spec.parent
                && f.task(p).is_none()
            {
                return Err(format!("board task {id} has no parent {p}"));
            }
        }
        for (s, st) in &self.sessions {
            let id = st.task(s);
            let t = f.task(&id).ok_or_else(|| {
                format!("board has no task {id} for session {s}, which the registry added")
            })?;
            if let Some(exp) = &st.last_output {
                let ok = matches!((exp, &t.phase), (Some(out), Phase::Done { result, .. }) if result == out)
                    || matches!((exp, &t.phase), (None, Phase::Failed { .. }));
                if !ok {
                    return Err(format!(
                        "board task {id} is {:?}, but the registry reported {exp:?}",
                        Some(&t.phase)
                    ));
                }
            }
        }
        Ok(self.stats.clone())
    }

    async fn ensure_worker(&mut self, s: &str) -> Option<&mut Board> {
        if !self.workers.contains_key(s) {
            let p = profile_of(s);
            match open(&self.host, &self.scope, Some(&p), self.retain.as_ref()).await {
                Ok(Some(b)) => self.keep_worker(s, b),
                Ok(None) => return None,
                Err(e) => {
                    self.fail(format!("open worker {s}: {e}"));
                    return None;
                }
            }
        }
        self.workers.get_mut(s)
    }

    async fn settle(&mut self) {
        let Some(h) = self.held.take() else { return };
        let Some(b) = self.ensure_worker(&h.session).await else {
            return;
        };
        let _ = b.catch_up().await;
        let before = b.fold().next();
        let res = b
            .submit_keyed(&h.key, h.write.at_ms, h.write.op.clone())
            .await;
        self.finished(h, res, before);
    }

    fn finished(&mut self, h: Held, res: Result<Applied, BoardError>, before: u64) {
        match res {
            Ok(a) => {
                *(if a.seq < before {
                    &mut self.stats.finish_replays
                } else {
                    &mut self.stats.finishes
                }) += 1;
                if let Some(st) = self.sessions.get_mut(&h.session) {
                    (st.last_output, st.claim, st.heard) = (Some(h.last), None, None);
                }
                self.close_worker(&h.session);
            }
            Err(Rejected(NotHolder)) => {
                self.stats.fenced += 1;
                self.fail(format!(
                    "finish {}: fenced, {} no longer holds the claim",
                    h.task, h.session
                ));
            }
            Err(e) => self.fail(format!("finish {} ({}): {e}", h.task, h.key)),
        }
    }

    async fn dispatcher_board(&mut self) -> Option<&mut Board> {
        self.settle().await;
        if self.dispatcher.is_none() {
            let mut b = match open(&self.host, &self.scope, None, self.retain.as_ref()).await {
                Ok(Some(b)) => b,
                Ok(None) => return None,
                Err(e) => {
                    self.fail(format!("open dispatcher: {e}"));
                    return None;
                }
            };
            let now = b.fold().now_ms();
            self.clock = self.clock.max(if now > 0 { now + LEASE_MS + 1 } else { 0 }) + 1;
            if let Err(e) = ensure_chartered(&mut b, self.clock).await {
                self.fail(format!("charter: {e}"));
                return None;
            }
            self.dispatcher = Some(b);
            self.reopen().await;
            if let Err(e) = self.restored() {
                self.fail(e);
            }
        }
        self.dispatcher.as_mut()
    }

    fn restored(&self) -> Res<()> {
        let Some(b) = self.dispatcher.as_ref() else {
            return Ok(());
        };
        for (id, t) in b.fold().tasks() {
            let l = &t.spec.labels;
            let Some(root) = l.get("root") else { continue };
            let (Some(s), Some(a)) = (l.get("session"), l.get("agent")) else {
                if !self.roots.contains(root) {
                    return Err(format!(
                        "reopen did not restore root {root} from board task {id}"
                    ));
                }
                continue;
            };
            let (Some(k), Ok(a)) = (task_attempt(id, s), a.parse::<u64>()) else {
                continue;
            };
            if self.agents.get(&(root.clone(), AgentId::new(a))) != Some(s) {
                return Err(format!(
                    "reopen did not restore agent {a} of {root} from board task {id}"
                ));
            }
            if self.sessions.get(s).is_none_or(|st| st.k < k) {
                return Err(format!(
                    "reopen did not restore session {s} at attempt {k} from board task {id}"
                ));
            }
        }
        Ok(())
    }

    async fn reopen(&mut self) {
        if mutated(Mutation::ReopenForgetsAgents) {
            return;
        }
        let Some(b) = self.dispatcher.as_mut() else {
            return;
        };
        if let Err(e) = b.catch_up().await {
            self.fail(format!("reopen: the subagent board did not refresh: {e}"));
            return;
        }
        let (mut roots, mut attempts, mut errors) = (Vec::new(), Vec::new(), Vec::new());
        let mut scan =
            |id: &TaskId, l: &BTreeMap<String, String>, parent: Option<TaskId>, live: bool| {
                let Some(root) = l.get("root") else { return };
                let (Some(s), Some(a)) = (l.get("session"), l.get("agent")) else {
                    if live {
                        roots.push(root.clone());
                    }
                    return;
                };
                match (task_attempt(id, s), a.parse::<u64>(), parent) {
                    (Some(k), Ok(a), Some(p)) => {
                        attempts.push((root.clone(), AgentId::new(a), s.clone(), p, k))
                    }
                    (_, _, p) if live => errors.push(format!(
                        "reopen: board task {id} has labels {l:?} and parent {p:?}"
                    )),
                    _ => {}
                }
            };
        for (id, t) in b.fold().tasks() {
            scan(id, &t.spec.labels, t.spec.parent.clone(), true);
        }
        for (id, t) in b.fold().evicted_tasks() {
            scan(id, &t.labels, t.parent.clone(), false);
        }
        self.roots.extend(roots);
        for e in errors {
            self.fail(e);
        }
        for (root, agent, s, parent, k) in attempts {
            self.agents.insert((root, agent), s.clone());
            let st = self
                .sessions
                .entry(s)
                .or_insert_with(|| Session::new(parent.clone(), k));
            if k > st.k {
                (st.k, st.parent) = (k, parent);
            }
        }
    }

    fn keep_worker(&mut self, s: &str, board: Board) {
        while self.opened.len() >= MAX_WORKER_BOARDS {
            let Some(oldest) = self.opened.pop_front() else {
                break;
            };
            self.workers.remove(&oldest);
        }
        self.opened.retain(|x| x != s);
        self.opened.push_back(s.to_owned());
        self.workers.insert(s.to_owned(), board);
    }
    fn close_worker(&mut self, s: &str) {
        if self.workers.remove(s).is_some() {
            self.opened.retain(|x| x != s);
        }
    }
    async fn worker(&mut self, s: &str) -> Option<&mut Board> {
        self.settle().await;
        self.ensure_worker(s).await
    }

    async fn dispatch_op(&mut self, key: &str, op: Op, ignore_terminal: bool, ctx: &str) -> bool {
        let at = self.tick();
        let Some(b) = self.fresh_dispatcher().await else {
            return false;
        };
        let before = b.fold().next();
        match b.submit_keyed(key, at, op).await {
            Ok(a) => a.seq >= before,
            Err(Rejected(Terminal)) if ignore_terminal => false,
            Err(e) => {
                self.fail(format!("{ctx}: {e}"));
                false
            }
        }
    }

    async fn phase(&mut self, task: &TaskId) -> Option<Phase> {
        fold_phase(self.fresh_dispatcher().await?.fold(), task).map(|(p, _)| p)
    }

    async fn post_task(&mut self, task: NewTask) {
        let id = task.id.clone();
        let (key, ctx) = (format!("post:{id}"), format!("post {id}"));
        if self.dispatch_op(&key, Op::Post { task }, false, &ctx).await {
            self.stats.posts += 1;
        }
    }

    async fn ensure_root(&mut self, root: &str) -> TaskId {
        self.hosts.host(root);
        let id = TaskId(format!("root:{root}"));
        if self.roots.insert(root.to_owned()) {
            let labels = BTreeMap::from([("root".into(), root.to_owned())]);
            let task = NewTask {
                id: id.clone(),
                parent: None,
                spec: format!("root session {root}"),
                labels,
                needs: Vec::new(),
                terms: Terms::default(),
            };
            self.post_task(task).await;
        }
        id
    }

    async fn post_claim(
        &mut self,
        s: &str,
        task: NewTask,
        held: Option<Held>,
    ) -> Result<Option<ClaimId>, NewTask> {
        let (id, worker) = (task.id.clone(), worker_of(s));
        if self.worker(s).await.is_some() {
            let (post_at, claim_at) = (self.tick(), self.tick());
            if let Some(b) = self.fresh_dispatcher().await
                && b.fold().task(&id).is_none()
            {
                let before = b.fold().next();
                let mut writes: Vec<_> = held.iter().map(|h| h.write.clone()).collect();
                let post_w = keyed_write(None, format!("post:{id}"), post_at, Op::Post { task });
                let op_c = Op::Claim {
                    task: id.clone(),
                    lease_ms: LEASE_MS,
                    fence: None,
                    cap: None,
                };
                let claim_w = keyed_write(
                    Some(worker.clone()),
                    format!("claim:{id}:1"),
                    claim_at,
                    op_c,
                );
                writes.extend([post_w, claim_w]);
                let (mut vs, _) = b.submit_group(writes).await;
                let (claimed, posted, finished) = (vs.pop(), vs.pop(), vs.pop());
                let claim = matches!(&claimed, Some(Ok(_)))
                    .then(|| latest_claim(b.fold(), &id, &worker).map(|(c, _)| c))
                    .flatten();
                match posted {
                    Some(Ok(a)) if a.seq >= before => self.stats.posts += 1,
                    Some(Err(e)) => self.fail(format!("post {id}: {e}")),
                    _ => {}
                }
                if let Some(h) = held {
                    let v =
                        finished.unwrap_or_else(|| Err(BoardError::Dropped("unsettled".into())));
                    self.finished(h, v, before);
                }
                match claimed {
                    Some(Ok(_)) => self.stats.claims += 1,
                    Some(Err(Rejected(Terminal))) | None => {}
                    Some(Err(e)) => self.fail(format!("claim {id} for {s}: {e}")),
                }
                return Ok(claim);
            }
        }
        if held.is_some() {
            self.held = held;
            self.settle().await;
        }
        Err(task)
    }

    fn claimed(&mut self, s: &str, claim: Option<ClaimId>) {
        if let Some(st) = self.sessions.get_mut(s) {
            if st.claim != claim {
                st.heard = None;
            }
            st.claim = claim;
        }
    }

    async fn claim(&mut self, s: &str, restored: bool) {
        let Some(id) = self.task_id(s) else { return };
        let (at, worker) = (self.tick(), worker_of(s));
        let Some(b) = self.worker(s).await else {
            return;
        };
        let _ = b.catch_up().await;
        let (phase, attempts) = fold_phase(b.fold(), &id).unzip();
        let (mut claims, mut took_over, mut failure) = (0, false, None);
        let claim = match phase {
            Some(Phase::Claimed {
                claim,
                worker: h,
                until_ms,
            }) if h == worker && until_ms > at => Some(claim),
            Some(p) if p.terminal() => None,
            Some(_) => {
                let key = format!("claim:{id}:{}", attempts.unwrap_or(0) + 1);
                let op = Op::Claim {
                    task: id.clone(),
                    lease_ms: LEASE_MS,
                    fence: None,
                    cap: None,
                };
                match b.submit_keyed(&key, at, op).await {
                    Ok(_) => {
                        claims = 1;
                        latest_claim(b.fold(), &id, &worker).map(|(c, over)| {
                            took_over = over;
                            c
                        })
                    }
                    Err(Rejected(Terminal)) => None,
                    Err(e) => {
                        failure = Some(format!("claim {id} for {s}: {e}"));
                        None
                    }
                }
            }
            None => {
                failure = Some(format!("claim {id}: the task was never posted"));
                None
            }
        };
        self.stats.reclaims += u64::from(restored && claim.is_some());
        self.stats.claims += claims;
        self.stats.takeovers += u64::from(took_over);
        if let Some(err) = failure {
            self.fail(err);
        }
        self.claimed(s, claim);
    }

    async fn post_or_group(&mut self, s: &str, task: NewTask) -> Option<Option<ClaimId>> {
        match self.post_claim(s, task, None).await {
            Ok(claim) => Some(claim),
            Err(task) => {
                self.post_task(task).await;
                None
            }
        }
    }
    async fn finish_claim(&mut self, s: &str, grouped: Option<Option<ClaimId>>, restored: bool) {
        match grouped {
            Some(claim) => self.claimed(s, claim),
            None => self.claim(s, restored).await,
        }
    }

    async fn added(
        &mut self,
        root: &str,
        id: AgentId,
        s: &str,
        parent: Option<AgentId>,
        spec: &str,
    ) {
        self.agents.insert((root.to_owned(), id), s.to_owned());
        if let Some(st) = self.sessions.get(s) {
            if st.claim.is_none() {
                self.claim(s, true).await;
            }
            return;
        }
        let root_id = self.ensure_root(root).await;
        let parent_task = parent.and_then(|p| self.agents.get(&(root.to_owned(), p)).cloned());
        let parent_task = parent_task
            .and_then(|p| self.task_id(&p))
            .unwrap_or(root_id);
        let mut k = 0;
        if let Some(b) = self.fresh_dispatcher().await {
            let f = b.fold();
            while f.task(&task_of(s, k + 1)).is_some() || f.gone(&task_of(s, k + 1)) {
                k += 1;
            }
        }
        let restored = k > 0;
        let grouped = if restored {
            None
        } else {
            k = 1;
            let t = session_task(root, s, id, &parent_task, k, spec);
            self.post_or_group(s, t).await
        };
        self.sessions
            .insert(s.to_owned(), Session::new(parent_task, k));
        self.finish_claim(s, grouped, restored).await;
    }

    async fn session_of(&mut self, root: &str, id: AgentId) -> Option<String> {
        if self.dispatcher.is_none() {
            let _ = self.dispatcher_board().await;
        }
        self.agents.get(&(root.to_owned(), id)).cloned()
    }

    async fn running(&mut self, root: &str, id: AgentId, s: &str) {
        let Some(st) = self.sessions.get(s) else {
            return;
        };
        let (cur, parent, k) = (st.task(s), st.parent.clone(), st.k);
        let task = session_task(root, s, id, &parent, k + 1, "reused");
        let held = self.held.take_if(|h| h.session == s && h.task == cur);
        let res = match held {
            Some(h) => self.post_claim(s, task, Some(h)).await,
            None => Err(task),
        };
        let grouped = match res {
            Ok(claim) => Some(claim),
            Err(task) => {
                match self.phase(&cur).await {
                    Some(Phase::Cancelled { .. }) => {
                        self.stats.late += 1;
                        return;
                    }
                    Some(p) if p.terminal() => {}
                    _ => return,
                }
                self.post_or_group(s, task).await
            }
        };
        self.stats.reuses += 1;
        if let Some(st) = self.sessions.get_mut(s) {
            (st.k, st.claim, st.heard, st.last_output) = (k + 1, None, None, None);
        }
        self.finish_claim(s, grouped, false).await;
    }

    async fn finish(
        &mut self,
        root: &str,
        id: AgentId,
        s: &str,
        status: &AgentStatus,
        rev: Option<u64>,
    ) {
        let outcome = match status {
            AgentStatus::Completed { output } => Outcome::Done(output.to_string()),
            AgentStatus::Failed { error } => Outcome::Failed(error.clone()),
            _ => return,
        };
        let k = self.sessions.get(s).map_or(0, |st| st.k);
        let mut key = rev.map_or_else(|| format!("finish:{s}:k{k}"), |r| format!("finish:{s}:{r}"));
        let event = EventId(format!("{}#{key}", worker_of(s)));
        let cur = self.task_id(s);
        let replayed = self.fresh_dispatcher().await.and_then(|b| {
            let f = b.fold();
            let Ok(seq) = f.outcome(&event)? else {
                return Some(false);
            };
            Some(cur.as_ref().is_some_and(|c| {
                f.entries()
                    .iter()
                    .find(|e| e.seq == *seq)
                    .is_none_or(|e| e.task != *c)
                    && f.task(c).is_some_and(|t| !t.phase.terminal())
            }))
        });
        match replayed {
            Some(true) => key = format!("{key}@{}", self.sessions.get(s).map_or(0, |st| st.k)),
            Some(false) => {
                self.stats.finish_replays += 1;
                return;
            }
            None => {}
        }
        if let Some(c) = self.task_id(s)
            && matches!(self.phase(&c).await, Some(Phase::Cancelled { .. }))
        {
            self.stats.late += 1;
            return;
        }
        self.running(root, id, s).await;
        if self.sessions.get(s).is_some_and(|st| st.claim.is_none()) {
            self.claim(s, false).await;
        }
        let Some(st) = self.sessions.get(s) else {
            return;
        };
        let task = st.task(s);
        let Some(claim) = st.claim.clone() else {
            let p = self.phase(&task).await;
            self.fail(format!(
                "finish {task} ({key}): {s} holds no claim, the task is {p:?}"
            ));
            return;
        };
        if let Err(e) = self.heed_heard(s).await {
            self.fail(format!("finish {task} ({key}): {e}"));
        }
        let last = if let Outcome::Done(out) = &outcome {
            Some(out.clone())
        } else {
            None
        };
        let at = self.tick();
        if self.worker(s).await.is_none() {
            return;
        }
        let op = Op::Finish {
            task: task.clone(),
            claim,
            outcome,
        };
        let write = keyed_write(Some(worker_of(s)), key.clone(), at, op);
        self.held = Some(Held {
            session: s.to_owned(),
            task,
            write,
            key,
            last,
        });
    }

    async fn reply(&mut self, s: &str, key: &str, body: String, steer: bool) {
        let Some(task) = self.task_id(s) else { return };
        let (op, ctx) = (Op::Reply { task, body }, format!("reply {key}"));
        if self.dispatch_op(key, op, false, &ctx).await {
            *if steer {
                &mut self.stats.steers
            } else {
                &mut self.stats.replies
            } += 1;
        }
    }

    async fn reply_all(&mut self, root: &str, mid: &str, agents: Vec<AgentId>) {
        for a in agents {
            if let Some(s) = self.session_of(root, a).await {
                let key = format!("reply:{root}:{mid}:{a}");
                self.reply(&s, &key, format!("message {mid}"), false).await;
            }
        }
    }

    async fn cancel(&mut self, s: &str) {
        let Some(task) = self.task_id(s) else { return };
        if self.phase(&task).await.is_none_or(|p| p.terminal()) {
            return;
        }
        let (key, op) = (
            format!("cancel:{task}"),
            Op::Cancel {
                task,
                reason: "closed".into(),
            },
        );
        if self.dispatch_op(&key, op, true, &key).await {
            self.stats.cancels += 1;
        }
        if let Some(st) = self.sessions.get_mut(s) {
            (st.claim, st.last_output) = (None, None);
        }
        self.close_worker(s);
    }

    async fn status(&mut self, root: &str, id: AgentId, status: &AgentStatus, rev: Option<u64>) {
        let Some(s) = self.session_of(root, id).await else {
            return;
        };
        if rev.is_some() {
            self.finish(root, id, &s, status, rev).await;
            return;
        }
        use AgentStatus as S;
        match status {
            S::Running => self.running(root, id, &s).await,
            S::Interrupted => {
                let key = format!("steer:{s}:{}", self.tick());
                self.reply(&s, &key, "interrupt".into(), true).await;
            }
            S::Closed => self.cancel(&s).await,
            S::Completed { .. } | S::Failed { .. } => self.finish(root, id, &s, status, None).await,
            S::Pending | S::Closing => {}
        }
    }

    async fn reconcile(&mut self, root: &str, finished: Vec<(AgentId, AgentStatus, Option<u64>)>) {
        for (id, status, rev) in finished {
            if let Some(s) = self.session_of(root, id).await
                && let Some(task) = self.task_id(&s)
                && self.phase(&task).await.is_some_and(|p| !p.terminal())
            {
                self.finish(root, id, &s, &status, rev).await;
            }
        }
    }
}

impl Coordination for BoardCoordination {
    fn observe(&self, root: &str, update: &AgentUpdate) {
        let root = root.to_owned();
        match update {
            AgentUpdate::Added(d) => {
                let (id, s, p, task) = (d.id, d.session_id.clone(), d.parent, d.task.clone());
                self.send_change(move |i| {
                    Box::pin(async move { i.added(&root, id, &s, p, &task).await })
                });
            }
            AgentUpdate::Status { id, status } => {
                let (id, st) = (*id, status.clone());
                self.send_change(move |i| {
                    Box::pin(async move { i.status(&root, id, &st, None).await })
                });
            }
            AgentUpdate::Completion {
                id,
                status,
                revision,
            } => {
                let (id, st, rev) = (*id, status.clone(), Some(*revision));
                self.send_change(move |i| {
                    Box::pin(async move { i.status(&root, id, &st, rev).await })
                });
            }
            AgentUpdate::Message(m) => {
                let mid = m.message_id.value().to_string();
                let agents: Vec<_> = m
                    .thread
                    .participants
                    .iter()
                    .filter_map(|p| match p {
                        MessageSender::Agent { agent_id } => Some(*agent_id),
                        _ => None,
                    })
                    .collect();
                self.send_change(move |i| {
                    Box::pin(async move { i.reply_all(&root, &mid, agents).await })
                });
            }
            AgentUpdate::Event { .. } => {}
        }
    }
    fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }
    fn reconcile(&self, root: &str, finished: Vec<(AgentId, AgentStatus, Option<u64>)>) {
        let root = root.to_owned();
        self.send_change(move |i| Box::pin(async move { i.reconcile(&root, finished).await }));
    }
    fn agents<'a>(&'a self, root: &'a str) -> ResFut<'a, BoardAgents> {
        let root = root.to_owned();
        self.call_res(move |i| Box::pin(async move { i.agents(&root).await }))
    }
    fn brief<'a>(&'a self, session: &'a str) -> ResFut<'a, Option<String>> {
        let s = session.to_owned();
        self.call_res(move |i| Box::pin(async move { i.brief_text(&s).await }))
    }
    fn steers<'a>(&'a self, session: &'a str) -> ResFut<'a, Vec<String>> {
        let s = session.to_owned();
        self.call_res(move |i| Box::pin(async move { i.boundary(&s).await }))
    }
    fn attach(&self, registry: Weak<Registry>) {
        self.hosts.registry.set(Some(registry));
    }
    fn detach(&self) {
        self.hosts.stop_all();
    }
    fn release_root(&self, root: &str) {
        self.hosts.pools.update(|m| drop(m.remove(root)));
        if let Some(h) = self.hosts.hosted.update(|m| m.remove(root)) {
            h.stop.abort();
        }
    }
}

#[derive(Clone)]
pub struct Dispatching {
    pub policy: Policy,
    pub brief: BriefPolicy,
    pub lease_ms: u64,
    pub poll_ms: u64,
    pub now_ms: PoolClock,
}

impl Default for Dispatching {
    fn default() -> Self {
        Self {
            policy: dispatch_policy(),
            brief: BRIEF,
            lease_ms: DISPATCH_LEASE_MS,
            poll_ms: DISPATCH_POLL_MS,
            now_ms: Arc::new(nanocode_platform::unix_millis),
        }
    }
}

pub fn dispatch_policy() -> Policy {
    Policy {
        roles: vec![Role {
            name: DISPATCH_ROLE.into(),
            labels: BTreeMap::from([(DISPATCH_LABEL.into(), DISPATCH_ROLE.into())]),
            cost_nano_usd: 1,
            placement: "subagents".into(),
        }],
        member_label: "member".into(),
        project_label: "project".into(),
        intent_prefix: "dispatch/".into(),
        budgets: Budgets {
            agents_per_member_max: 4,
            agents_per_project_max: 8,
            nano_usd_max: 8,
        },
        idle_retire_ms: DISPATCH_IDLE_RETIRE_MS,
        start_timeout_ms: DISPATCH_LEASE_MS,
        start_attempts_max: 2,
    }
}

pub fn dispatch_scope(scope: &str, root: &str) -> String {
    format!("{scope}-dispatch-{}", profile_of(root))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostedView {
    pub scope: String,
    pub intents: Vec<Intent>,
    pub agents: Vec<Agent>,
    pub phases: BTreeMap<String, Phase>,
}

#[derive(Clone)]
struct Hosted {
    pool: Arc<SubagentPool>,
    policy: Policy,
    stop: AbortHandle,
}

struct Hosts {
    host: Arc<dyn LogHost>,
    scope: String,
    registry: Atom<Option<Weak<Registry>>>,
    dispatching: Atom<Option<Dispatching>>,
    hosted: Atom<BTreeMap<String, Hosted>>,
    pools: Atom<BTreeMap<String, Arc<SubagentPool>>>,
}

impl Hosts {
    fn new(host: Arc<dyn LogHost>, scope: &str) -> Self {
        Self {
            host,
            scope: scope.to_owned(),
            registry: Atom::new(None),
            dispatching: Atom::new(Some(Dispatching::default())),
            hosted: Atom::new(BTreeMap::new()),
            pools: Atom::new(BTreeMap::new()),
        }
    }

    fn host(&self, root: &str) {
        if self.hosted.read(|h| h.contains_key(root)) {
            return;
        }
        let Some(d) = Option::clone(&self.dispatching.get()) else {
            return;
        };
        let Some(reg) = self.registry.read(|r| r.as_ref().and_then(Weak::upgrade)) else {
            return;
        };
        let Some(parent) = reg.session_handle(root) else {
            return;
        };
        let placed = Arc::new(SubagentPool::clocked(
            parent,
            &reg,
            root,
            Arc::clone(&d.now_ms),
        ));
        let pool = self.pools.update(|m| {
            Arc::clone(
                m.entry(root.to_owned())
                    .or_insert_with(|| Arc::clone(&placed)),
            )
        });
        let scope = dispatch_scope(&self.scope, root);
        let (serving, stop) = abortable(serve(
            Arc::clone(&self.host),
            scope,
            Arc::clone(&pool),
            d.clone(),
        ));
        let h = Hosted {
            pool,
            policy: d.policy,
            stop,
        };
        let ok = self
            .hosted
            .update(|m| !m.contains_key(root) && m.insert(root.to_owned(), h.clone()).is_none());
        if ok
            && !spawn_bg(async move {
                let _ = serving.await;
            })
        {
            self.hosted.update(|m| drop(m.remove(root)));
        }
    }

    fn stop_all(&self) {
        for h in self.hosted.update(std::mem::take).into_values() {
            h.stop.abort();
        }
    }

    async fn view(&self, root: &str) -> Res<Option<HostedView>> {
        let Some(h) = self.hosted.read(|m| m.get(root).cloned()) else {
            return Ok(None);
        };
        let scope = dispatch_scope(&self.scope, root);
        let board = open_plain(&self.host, &scope, Some(AUDITOR)).await?;
        let f = board.fold();
        let intents = nanocode_dispatch::intents(f, &h.policy);
        let it = intents
            .iter()
            .filter_map(|i| Some((i.task.0.clone(), f.task(&i.task)?.phase.clone())));
        let phases = it.collect();
        let agents = h.pool.agents().await;
        Ok(Some(HostedView {
            scope,
            intents,
            agents,
            phases,
        }))
    }

    async fn post(&self, root: &str, task: NewTask) -> Res<()> {
        let now = self.dispatching.read(|d| d.as_ref().map(|d| (d.now_ms)()));
        let now = now.ok_or("dispatching is off")?;
        let scope = dispatch_scope(&self.scope, root);
        let mut b = open_plain(&self.host, &scope, Some(DISPATCH_POSTER)).await?;
        match b.submit(now, Op::Post { task }).await {
            Ok(_) | Err(Rejected(Exists)) => Ok(()),
            Err(e) => Err(format!("post to {scope}: {e}")),
        }
    }
}
impl Drop for Hosts {
    fn drop(&mut self) {
        self.stop_all();
    }
}

async fn nap(ms: u64) {
    nanocode_platform::sleep(Duration::from_millis(ms.max(1))).await;
}

async fn open_dispatcher(host: &Arc<dyn LogHost>, scope: &str, d: &Dispatching) -> Res<Dispatcher> {
    let mut b = open_plain(host, scope, None).await?;
    let e = ensure_chartered(&mut b, (d.now_ms)()).await;
    e.map_err(|e| format!("charter {scope}: {e}"))?;
    Ok(Dispatcher::new(b, d.policy.clone(), d.brief))
}

async fn serve(host: Arc<dyn LogHost>, scope: String, pool: Arc<SubagentPool>, d: Dispatching) {
    let mut disp = loop {
        match open_dispatcher(&host, &scope, &d).await {
            Ok(disp) => break disp,
            Err(error) => {
                nanocode_trace::warn!(%scope, %error, "could not open the dispatch board");
                nap(d.poll_ms).await;
            }
        }
    };
    loop {
        let now = (d.now_ms)();
        let wake = match disp.pass(&*pool, now).await {
            Ok(pass) => {
                for failure in &pass.failures {
                    nanocode_trace::warn!(%scope, ?failure, "a dispatch pass failed a step");
                }
                pass.wake_at_ms
            }
            Err(error) => {
                nanocode_trace::warn!(%scope, ?error, "a dispatch pass failed");
                None
            }
        };
        work(&host, &scope, claims(&disp, &pool, &d, now), now).await;
        let poll = now.saturating_add(d.poll_ms);
        nap(wake.map_or(poll, |at| at.min(poll)).saturating_sub(now)).await;
    }
}

fn claims(disp: &Dispatcher, pool: &SubagentPool, d: &Dispatching, now: u64) -> Vec<(String, Op)> {
    let (f, mut ops) = (disp.board().fold(), Vec::new());
    for intent in nanocode_dispatch::intents(f, &d.policy) {
        let agent = match &intent.state {
            IntentState::Live { agent } => agent.clone(),
            IntentState::Starting { .. } => agent_name(&intent.id),
            _ => continue,
        };
        if pool.agent_id(&agent).is_none() {
            continue;
        }
        let task = intent.task;
        let op = match f.task(&task).map(|t| &t.phase) {
            Some(Phase::Open) if pool.ended(&agent) != Some(Ended::Stopped) => Some(Op::Claim {
                task,
                lease_ms: d.lease_ms,
                fence: None,
                cap: None,
            }),
            Some(Phase::Claimed {
                claim,
                worker,
                until_ms,
            }) if *worker == disp.worker_of(&agent) => {
                let claim = claim.clone();
                match pool.ended(&agent) {
                    e @ (Some(Ended::Completed(_) | Ended::Failed(_))) => {
                        let outcome = match e.unwrap() {
                            Ended::Completed(o) => Outcome::Done(o),
                            Ended::Failed(e) => Outcome::Failed(e),
                            _ => unreachable!(),
                        };
                        Some(Op::Finish {
                            task,
                            claim,
                            outcome,
                        })
                    }
                    Some(Ended::Stopped) => Some(Op::Release {
                        task,
                        claim,
                        note: format!("{agent} stopped"),
                    }),
                    None if until_ms.saturating_sub(now) < d.lease_ms / 2 => Some(Op::Renew {
                        task,
                        claim,
                        lease_ms: d.lease_ms,
                    }),
                    None => None,
                }
            }
            _ => None,
        };
        if let Some(op) = op {
            ops.push((agent, op));
        }
    }
    ops
}

async fn work(host: &Arc<dyn LogHost>, scope: &str, ops: Vec<(String, Op)>, now: u64) {
    for (agent, op) in ops {
        let w = match identity(Some(&agent)) {
            Ok(w) => w,
            Err(error) => {
                nanocode_trace::warn!(%scope, %agent, %error, "no worker identity");
                continue;
            }
        };
        let res = match Board::open(Arc::clone(host), scope, w).await {
            Ok(mut b) => b.submit(now, op).await.map(drop),
            Err(e) => Err(e),
        };
        if let Err(error) = res {
            nanocode_trace::warn!(%scope, %agent, %error, "a pooled agent's board write failed");
        }
    }
}
