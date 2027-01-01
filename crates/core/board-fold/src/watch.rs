use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::{
    Change, Entry, Event, EventId, Fold, Op, Phase, Rejection, Task, TaskId,
    access::{Actor, Denied},
    ensure,
    sim::{Mutation, mutated},
};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Key {
    Cursor {
        actor: String,
        scope: Option<TaskId>,
    },
    Watcher {
        watcher: String,
        thread: TaskId,
    },
}

impl Key {
    pub fn actor(&self) -> &str {
        match self {
            Self::Cursor { actor, .. } => actor,
            Self::Watcher { watcher, .. } => watcher,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Posted,
    Claimed,
    Renewed,
    Released,
    Finished,
    Cancelled,
    Replied,
    Moved,
    Relabeled,
    Ranked,
    Synced,
    Reparented,
    Steered,
    Reported,
}

impl Change {
    pub const fn kind(&self) -> Kind {
        match self {
            Self::Posted => Kind::Posted,
            Self::Claimed { .. } => Kind::Claimed,
            Self::Renewed { .. } => Kind::Renewed,
            Self::Released { .. } => Kind::Released,
            Self::Finished(_) => Kind::Finished,
            Self::Cancelled { .. } => Kind::Cancelled,
            Self::Replied { .. } => Kind::Replied,
            Self::Tasks(_) => Kind::Moved,
            Self::Relabeled { .. } => Kind::Relabeled,
            Self::Ranked { .. } => Kind::Ranked,
            Self::Synced(_) => Kind::Synced,
            Self::Reparented { .. } => Kind::Reparented,
            Self::Steered(_) => Kind::Steered,
            Self::Reported { .. } => Kind::Reported,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    #[serde(default)]
    pub under: Option<TaskId>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub kinds: BTreeSet<Kind>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    pub tries: u64,
    pub backoff_ms: u64,
    pub backoff_cap_ms: u64,
}

impl Policy {
    pub fn backoff(&self, tries: u64) -> u64 {
        let shift = u32::try_from(tries.saturating_sub(1)).ok();
        let doubled = shift.and_then(|s| 1_u64.checked_shl(s)).unwrap_or(u64::MAX);
        self.backoff_ms
            .saturating_mul(doubled)
            .min(self.backoff_cap_ms)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
pub enum Step {
    Consume {
        key: Key,
        lease: Option<EventId>,
        from: u64,
        to: u64,
        effects: Vec<Op>,
    },
    Watch {
        watcher: String,
        filter: Filter,
        policy: Policy,
    },
    Unwatch {
        watcher: String,
    },
    Take {
        watcher: String,
        thread: TaskId,
        at: u64,
        upto: u64,
        lease_ms: u64,
    },
    Fail {
        watcher: String,
        thread: TaskId,
        lease: EventId,
        error: String,
    },
    Bury {
        watcher: String,
        thread: TaskId,
        at: u64,
    },
    Schedule {
        id: String,
        by: String,
        send: Box<Op>,
        first_ms: u64,
        every_ms: Option<u64>,
        until_ms: Option<u64>,
        times: Option<u64>,
    },
    Fire {
        id: String,
        n: u64,
    },
    Unschedule {
        id: String,
        by: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    Stale { position: u64 },
    Backward,
    Ahead,
    UnknownWatcher,
    NotHead { head: Option<u64> },
    Leased { until_ms: u64 },
    Backoff { until_ms: u64 },
    Exhausted,
    Untried,
    NotLease,
    Effect(Box<Rejection>),
    Unsendable,
    Exists,
    UnknownSchedule,
    NotDue { due_ms: Option<u64> },
    NotCreator,
    Shape,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Attempt {
    Idle {
        tries: u64,
        not_before_ms: u64,
    },
    Leased {
        lease: EventId,
        until_ms: u64,
        tries: u64,
        upto: u64,
    },
}

impl Attempt {
    pub const fn tries(&self) -> u64 {
        match self {
            Self::Idle { tries, .. } | Self::Leased { tries, .. } => *tries,
        }
    }
}

pub const BATCH: usize = 16;
const FRESH: Attempt = Attempt::Idle {
    tries: 0,
    not_before_ms: 0,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lane {
    pub pending: VecDeque<u64>,
    pub done: u64,
    pub attempt: Attempt,
    pub narrow: u64,
}

impl Lane {
    pub const fn single(&self, at: u64) -> bool {
        self.attempt.tries() > 0 || at <= self.narrow
    }

    pub fn head(&self) -> Option<u64> {
        if mutated(Mutation::WatchOutOfOrder) {
            self.pending.back().copied()
        } else {
            self.pending.front().copied()
        }
    }

    fn check_head(&self, at: u64) -> Result<(), Refusal> {
        ensure(
            self.head() == Some(at),
            Refusal::NotHead { head: self.head() },
        )
    }

    fn check_lease(&self, lease: &EventId) -> Result<u64, Refusal> {
        match &self.attempt {
            Attempt::Leased {
                lease: held, upto, ..
            } if held == lease || mutated(Mutation::AckIgnoresLease) => Ok(*upto),
            _ => Err(Refusal::NotLease),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watcher {
    pub filter: Filter,
    pub policy: Policy,
    pub since: u64,
    pub lanes: BTreeMap<TaskId, Lane>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeadLetter {
    pub watcher: String,
    pub thread: TaskId,
    pub at: u64,
    pub tries: u64,
    pub error: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    pub by: String,
    pub send: Op,
    pub first_ms: u64,
    pub every_ms: Option<u64>,
    pub until_ms: Option<u64>,
    pub times: Option<u64>,
    pub sent: u64,
    pub slot: u64,
    pub ended: Option<String>,
}

impl Schedule {
    pub fn slot_ms(&self, slot: u64) -> Option<u64> {
        match self.every_ms {
            None => (slot == 0).then_some(self.first_ms),
            Some(every) => self.first_ms.checked_add(every.checked_mul(slot)?),
        }
    }

    pub fn due_ms(&self) -> Option<u64> {
        let stops = !mutated(Mutation::FireIgnoresStop);
        if self.ended.is_some() || (stops && self.times.is_some_and(|t| self.sent >= t)) {
            return None;
        }
        let due = self.slot_ms(self.slot)?;
        if stops && self.until_ms.is_some_and(|u| due > u) {
            return None;
        }
        Some(if mutated(Mutation::FireEarly) {
            self.first_ms
        } else {
            due
        })
    }

    fn after(&self, now_ms: u64) -> u64 {
        let next = self.slot + 1;
        match self.every_ms {
            Some(e) if now_ms >= self.first_ms && !mutated(Mutation::FireReplays) => {
                next.max((now_ms - self.first_ms) / e + 1)
            }
            _ => next,
        }
    }

    pub fn send(&self, n: u64) -> Op {
        match &self.send {
            Op::Post { task } if self.every_ms.is_some() => {
                let mut task = task.clone();
                task.id = TaskId(format!("{}/{n}", task.id));
                Op::Post { task }
            }
            send => send.clone(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marks {
    #[serde(with = "crate::pairs")]
    cursors: BTreeMap<Key, u64>,
    watchers: BTreeMap<String, Watcher>,
    schedules: BTreeMap<String, Schedule>,
    authors: BTreeMap<EventId, String>,
    dead: Vec<DeadLetter>,
    indexed: usize,
}

impl Marks {
    pub(crate) fn lanes_hold(&self, task: &TaskId) -> bool {
        self.watchers.values().any(|w| w.lanes.contains_key(task))
    }

    pub const fn new() -> Self {
        Self {
            cursors: BTreeMap::new(),
            watchers: BTreeMap::new(),
            schedules: BTreeMap::new(),
            authors: BTreeMap::new(),
            dead: Vec::new(),
            indexed: 0,
        }
    }

    pub const fn watchers(&self) -> &BTreeMap<String, Watcher> {
        &self.watchers
    }
    pub const fn schedules(&self) -> &BTreeMap<String, Schedule> {
        &self.schedules
    }
    pub fn dead(&self) -> &[DeadLetter] {
        &self.dead
    }
    pub fn author(&self, event: &EventId) -> Option<&str> {
        self.authors.get(event).map(String::as_str)
    }
    pub fn lane(&self, watcher: &str, thread: &TaskId) -> Option<&Lane> {
        self.watchers.get(watcher)?.lanes.get(thread)
    }

    fn lane_mut(&mut self, watcher: &str, thread: &TaskId) -> Option<&mut Lane> {
        self.watchers.get_mut(watcher)?.lanes.get_mut(thread)
    }

    fn bury(&mut self, watcher: &str, thread: &TaskId, error: String) {
        let Some(lane) = self.lane_mut(watcher, thread) else {
            return;
        };
        let Some(at) = lane.head() else { return };
        let tries = lane.attempt.tries();
        lane.done = lane.done.max(at);
        lane.pending.retain(|&p| p != at);
        lane.attempt = FRESH;
        self.dead.push(DeadLetter {
            watcher: watcher.to_owned(),
            thread: thread.clone(),
            at,
            tries,
            error,
        });
    }
}

pub fn ancestors<'a>(
    tasks: &'a BTreeMap<TaskId, Box<Task>>,
    id: &'a TaskId,
) -> impl Iterator<Item = &'a TaskId> + 'a {
    std::iter::successors(Some(id), |at| {
        tasks.get(*at).and_then(|t| t.spec.parent.as_ref())
    })
    .enumerate()
    .map(move |(hop, at)| {
        assert!(
            hop <= tasks.len(),
            "the parent links above {id} loop: a move let a cycle into the board"
        );
        at
    })
}

pub fn root(tasks: &BTreeMap<TaskId, Box<Task>>, id: &TaskId) -> TaskId {
    ancestors(tasks, id).last().unwrap_or(id).clone()
}

pub fn under(tasks: &BTreeMap<TaskId, Box<Task>>, id: &TaskId, above: &TaskId) -> bool {
    ancestors(tasks, id).any(|at| at == above)
}

impl Filter {
    pub fn matches(&self, tasks: &BTreeMap<TaskId, Box<Task>>, entry: &Entry) -> bool {
        if !self.kinds.is_empty() && !self.kinds.contains(&entry.change.kind()) {
            return false;
        }
        if self
            .under
            .as_ref()
            .is_some_and(|above| !under(tasks, &entry.task, above))
        {
            return false;
        }
        if self.labels.is_empty() {
            return true;
        }
        let has = |id: &TaskId| {
            tasks.get(id).is_some_and(|t| {
                self.labels
                    .iter()
                    .all(|(k, v)| t.spec.labels.get(k) == Some(v))
            })
        };
        has(&entry.task) || has(&root(tasks, &entry.task))
    }
}

impl Fold {
    pub const fn marks(&self) -> &Marks {
        &self.marks
    }

    pub fn position(&self, key: &Key) -> u64 {
        match key {
            Key::Cursor { .. } => self.marks.cursors.get(key).copied().unwrap_or_default(),
            Key::Watcher { watcher, thread } => {
                self.marks.lane(watcher, thread).map_or(0, |l| l.done)
            }
        }
    }

    pub fn head(&self, watcher: &str, thread: &TaskId) -> Option<u64> {
        self.marks.lane(watcher, thread)?.head()
    }

    pub fn due_ms(&self) -> Option<u64> {
        let schedules = self.marks.schedules.values().filter_map(Schedule::due_ms);
        let lanes = self
            .marks
            .watchers
            .values()
            .flat_map(|w| w.lanes.values())
            .filter(|l| !l.pending.is_empty())
            .map(|l| match l.attempt {
                Attempt::Idle { not_before_ms, .. } => not_before_ms,
                Attempt::Leased { until_ms, .. } => until_ms,
            });
        let leases = self.tasks.values().filter_map(|t| match t.phase {
            Phase::Claimed { until_ms, .. } => Some(until_ms),
            _ => None,
        });
        schedules.chain(lanes).chain(leases).min()
    }

    fn lane_of(&self, watcher: &str, thread: &TaskId) -> Result<(&Watcher, &Lane), Refusal> {
        let found = self
            .marks
            .watchers
            .get(watcher)
            .ok_or(Refusal::UnknownWatcher)?;
        let lane = found
            .lanes
            .get(thread)
            .ok_or(Refusal::NotHead { head: None })?;
        Ok((found, lane))
    }

    fn effects(&self, at_ms: u64, effects: &[Op]) -> Result<(), Refusal> {
        ensure(
            !effects.iter().any(|op| matches!(op, Op::Watch(_))),
            Refusal::Unsendable,
        )?;
        let wrap = |r| Refusal::Effect(Box::new(r));
        match effects {
            [] => Ok(()),
            [only] => self.check(at_ms, only).map_err(wrap),
            _ => {
                let mut scratch = self.clone();
                for (i, op) in effects.iter().enumerate() {
                    scratch.check(at_ms, op).map_err(wrap)?;
                    let inner = Event {
                        id: EventId(format!("check/{i}")),
                        by: String::new(),
                        at_ms,
                        op: op.clone(),
                    };
                    scratch.transition(scratch.next, &inner);
                }
                Ok(())
            }
        }
    }

    pub(crate) fn authorize_step(
        &self,
        actor: &Actor,
        by: &str,
        step: &Step,
    ) -> Result<(), Rejection> {
        if mutated(Mutation::WatchUnchecked) {
            return Ok(());
        }
        let a = &self.access;
        let acts = |name: &str| {
            ensure(
                Actor::parse(name).is_ok_and(|n| n.covers(actor) || actor.covers(&n)),
                Rejection::Access(Denied::NotWatcher),
            )
        };
        let creator = |made: &str| ensure(made == by, Rejection::Access(Denied::NotCreator));
        let wrap = |r| Rejection::Watch(Refusal::Effect(Box::new(r)));
        match step {
            Step::Consume { key, effects, .. } => {
                acts(key.actor())?;
                if let Key::Cursor { scope: Some(t), .. } | Key::Watcher { thread: t, .. } = key {
                    a.see(actor, t)?;
                }
                effects
                    .iter()
                    .try_for_each(|op| self.authorize(by, op).map_err(wrap))
            }
            Step::Watch {
                watcher, filter, ..
            } => {
                acts(watcher)?;
                filter.under.as_ref().map_or(Ok(()), |u| a.see(actor, u))
            }
            Step::Unwatch { watcher } => acts(watcher),
            Step::Take {
                watcher: w,
                thread: t,
                ..
            }
            | Step::Fail {
                watcher: w,
                thread: t,
                ..
            }
            | Step::Bury {
                watcher: w,
                thread: t,
                ..
            } => {
                acts(w)?;
                a.see(actor, t)
            }
            Step::Schedule { by: made, send, .. } => {
                creator(made)?;
                self.authorize(by, send).map_err(wrap)
            }
            Step::Fire { .. } => Ok(()),
            Step::Unschedule { by: made, .. } => creator(made),
        }
    }

    pub(crate) fn check_step(&self, at_ms: u64, step: &Step) -> Result<(), Rejection> {
        self.check_step_inner(at_ms, step).map_err(Rejection::Watch)
    }

    fn check_step_inner(&self, at_ms: u64, step: &Step) -> Result<(), Refusal> {
        let now = self.now_ms.max(at_ms);
        match step {
            Step::Consume {
                key,
                lease,
                from,
                to,
                effects,
            } => {
                let position = self.position(key);
                ensure(
                    *from == position || mutated(Mutation::ConsumeIgnoresCursor),
                    Refusal::Stale { position },
                )?;
                ensure(to > from, Refusal::Backward)?;
                ensure(*to < self.next, Refusal::Ahead)?;
                match (key, lease) {
                    (Key::Cursor { .. }, None) => {}
                    (Key::Watcher { watcher, thread }, Some(lease)) => {
                        let upto = self.lane_of(watcher, thread)?.1.check_lease(lease)?;
                        ensure(upto == *to, Refusal::NotHead { head: Some(upto) })?;
                    }
                    _ => return Err(Refusal::NotLease),
                }
                self.effects(at_ms, effects)
            }
            Step::Watch { policy, .. } => ensure(policy.tries > 0, Refusal::Shape),
            Step::Unwatch { watcher } => ensure(
                self.marks.watchers.contains_key(watcher),
                Refusal::UnknownWatcher,
            ),
            Step::Take {
                watcher: w,
                thread: t,
                at,
                upto,
                ..
            } => {
                let (found, lane) = self.lane_of(w, t)?;
                lane.check_head(*at)?;
                let batched = lane.pending.iter().take(BATCH).any(|p| p == upto);
                ensure(
                    upto >= at && batched && (!lane.single(*at) || upto == at),
                    Refusal::Shape,
                )?;
                match &lane.attempt {
                    Attempt::Leased { until_ms, .. }
                        if *until_ms > now && !mutated(Mutation::TakeIgnoresLease) =>
                    {
                        Err(Refusal::Leased {
                            until_ms: *until_ms,
                        })
                    }
                    Attempt::Idle { not_before_ms, .. }
                        if *not_before_ms > now && !mutated(Mutation::TakeIgnoresBackoff) =>
                    {
                        Err(Refusal::Backoff {
                            until_ms: *not_before_ms,
                        })
                    }
                    a if !mutated(Mutation::TriesUnbounded) && a.tries() >= found.policy.tries => {
                        Err(Refusal::Exhausted)
                    }
                    _ => Ok(()),
                }
            }
            Step::Fail {
                watcher: w,
                thread: t,
                lease,
                ..
            } => self.lane_of(w, t)?.1.check_lease(lease).map(drop),
            Step::Bury {
                watcher: w,
                thread: t,
                at,
            } => {
                let (found, lane) = self.lane_of(w, t)?;
                lane.check_head(*at)?;
                match &lane.attempt {
                    Attempt::Leased { until_ms, .. } if *until_ms > now => Err(Refusal::Leased {
                        until_ms: *until_ms,
                    }),
                    a if a.tries() >= found.policy.tries => Ok(()),
                    _ => Err(Refusal::Untried),
                }
            }
            Step::Schedule {
                id,
                send,
                every_ms,
                times,
                ..
            } => {
                ensure(!self.marks.schedules.contains_key(id), Refusal::Exists)?;
                ensure(
                    matches!(**send, Op::Post { .. } | Op::Reply { .. }),
                    Refusal::Unsendable,
                )?;
                ensure(*every_ms != Some(0) && *times != Some(0), Refusal::Shape)
            }
            Step::Fire { id, n } => {
                let s = self
                    .marks
                    .schedules
                    .get(id)
                    .ok_or(Refusal::UnknownSchedule)?;
                ensure(*n == s.sent, Refusal::Stale { position: s.sent })?;
                match s.due_ms() {
                    Some(due) if due <= now => Ok(()),
                    due_ms => Err(Refusal::NotDue { due_ms }),
                }
            }
            Step::Unschedule { id, by } => {
                let s = self
                    .marks
                    .schedules
                    .get(id)
                    .filter(|s| s.ended.is_none())
                    .ok_or(Refusal::UnknownSchedule)?;
                ensure(s.by == *by, Refusal::NotCreator)
            }
        }
    }

    fn inner(&mut self, seq: u64, id: EventId, by: &str, at_ms: u64, op: Op) {
        let inner = Event {
            id,
            by: by.to_owned(),
            at_ms,
            op,
        };
        self.seen.insert(inner.id.clone(), Ok(seq));
        self.access.record(&inner.by, &inner.id, &inner.op);
        self.transition(seq, &inner);
    }

    pub(crate) fn apply_step(&mut self, seq: u64, event: &Event, step: &Step) {
        let now = self.now_ms;
        match step {
            Step::Consume {
                key, to, effects, ..
            } => {
                for (i, op) in effects.iter().enumerate() {
                    let id = EventId(format!("{}/{i}", event.id));
                    self.marks
                        .authors
                        .insert(id.clone(), key.actor().to_owned());
                    self.inner(seq, id, &event.by, event.at_ms, op.clone());
                }
                match key {
                    Key::Cursor { .. } => {
                        self.marks.cursors.insert(key.clone(), *to);
                    }
                    Key::Watcher { watcher, thread } => {
                        if let Some(lane) = self.marks.lane_mut(watcher, thread) {
                            lane.done = *to;
                            lane.pending.retain(|p| p > to);
                            lane.attempt = FRESH;
                        }
                    }
                }
            }
            Step::Watch {
                watcher,
                filter,
                policy,
            } => {
                let same = self
                    .marks
                    .watchers
                    .get(watcher)
                    .is_some_and(|w| w.filter == *filter && w.policy == *policy);
                if !same {
                    self.marks.watchers.insert(
                        watcher.clone(),
                        Watcher {
                            filter: filter.clone(),
                            policy: *policy,
                            since: seq,
                            lanes: BTreeMap::new(),
                        },
                    );
                }
            }
            Step::Unwatch { watcher } => {
                self.marks.watchers.remove(watcher);
            }
            Step::Take {
                watcher: w,
                thread: t,
                upto,
                lease_ms,
                ..
            } => {
                if let Some(lane) = self.marks.lane_mut(w, t) {
                    lane.attempt = Attempt::Leased {
                        lease: event.id.clone(),
                        until_ms: now.saturating_add(*lease_ms),
                        tries: lane.attempt.tries() + 1,
                        upto: *upto,
                    };
                }
            }
            Step::Fail {
                watcher: w,
                thread: t,
                error,
                ..
            } => {
                let Some(found) = self.marks.watchers.get_mut(w) else {
                    return;
                };
                let policy = found.policy;
                let Some(lane) = found.lanes.get_mut(t) else {
                    return;
                };
                let tries = lane.attempt.tries();
                if let Attempt::Leased { upto, .. } = lane.attempt {
                    lane.narrow = lane.narrow.max(upto);
                }
                if tries >= policy.tries && !mutated(Mutation::TriesUnbounded) {
                    self.marks.bury(w, t, error.clone());
                } else {
                    lane.attempt = Attempt::Idle {
                        tries,
                        not_before_ms: now.saturating_add(policy.backoff(tries)),
                    };
                }
            }
            Step::Bury {
                watcher: w,
                thread: t,
                ..
            } => self.marks.bury(w, t, "exhausted".to_owned()),
            Step::Schedule {
                id,
                by,
                send,
                first_ms,
                every_ms,
                until_ms,
                times,
            } => {
                self.marks.schedules.insert(
                    id.clone(),
                    Schedule {
                        by: by.clone(),
                        send: (**send).clone(),
                        first_ms: *first_ms,
                        every_ms: *every_ms,
                        until_ms: *until_ms,
                        times: *times,
                        sent: 0,
                        slot: 0,
                        ended: None,
                    },
                );
            }
            Step::Fire { id, n } => {
                let Some(s) = self.marks.schedules.get(id) else {
                    return;
                };
                let (send, by) = (s.send(*n), s.by.clone());
                let sent = EventId(format!("fire/{id}/{n}"));
                let verdict = if self.seen.contains_key(&sent) {
                    Err(Rejection::Exists)
                } else {
                    self.authorize(&by, &send)
                        .and_then(|()| self.check(event.at_ms, &send))
                };
                if verdict.is_ok() {
                    self.inner(seq, sent, &by, event.at_ms, send);
                }
                if let Some(s) = self.marks.schedules.get_mut(id) {
                    s.sent += 1;
                    s.slot = s.after(now);
                    if let Err(r) = verdict {
                        s.ended = Some(format!("{r:?}"));
                    }
                }
            }
            Step::Unschedule { id, .. } => {
                if let Some(s) = self.marks.schedules.get_mut(id)
                    && !mutated(Mutation::UnscheduleIgnored)
                {
                    s.ended = Some("cancelled".to_owned());
                }
            }
        }
    }

    pub(crate) fn index_marks(&mut self) {
        let base = self.retention.base();
        let Self {
            entries,
            tasks,
            marks,
            access,
            ..
        } = self;
        let from = marks.indexed.saturating_sub(base).min(entries.len());
        for entry in &entries[from..] {
            let author = marks.authors.get(&entry.event);
            let thread = root(tasks, &entry.task);
            for (name, w) in &mut marks.watchers {
                if entry.seq <= w.since
                    || (author == Some(name) && !mutated(Mutation::WatchSeesOwnWrites))
                    || !w.filter.matches(tasks, entry)
                    || !Actor::parse(name).is_ok_and(|a| access.reads(&a, &entry.task.0))
                {
                    continue;
                }
                let lane = w.lanes.entry(thread.clone()).or_insert(Lane {
                    pending: VecDeque::new(),
                    done: 0,
                    attempt: FRESH,
                    narrow: 0,
                });
                if entry.seq > lane.done && lane.pending.back() != Some(&entry.seq) {
                    lane.pending.push_back(entry.seq);
                }
            }
        }
        marks.indexed = base + entries.len();
    }
}
