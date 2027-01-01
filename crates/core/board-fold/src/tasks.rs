use std::{
    cmp::Ordering,
    collections::BTreeMap,
    hash::{DefaultHasher, Hash, Hasher},
};

use serde::{Deserialize, Serialize};

use crate::{
    Change, ClaimId, Event, Fold, NewTask, Op, Outcome, Phase, Rejection, Task, TaskId,
    access::{Actor, Can},
    ensure, ensure_with,
    schedule::{Invalid, Recur, Retry},
    sim::{Mutation, mutated},
    stage::Act,
};

pub const BATCH: usize = 100;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnFail {
    #[default]
    Cascade,
    Wait,
}

impl OnFail {
    pub fn is_cascade(&self) -> bool {
        *self == Self::Cascade
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Terms {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    #[serde(default, skip_serializing_if = "OnFail::is_cascade")]
    pub on_fail: OnFail,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recur: Option<Recur>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<Retry>,
    #[serde(default, skip_serializing_if = "crate::intent::Intent::is_task")]
    pub intent: crate::intent::Intent,
}

impl Terms {
    pub fn due(due_at_ms: u64) -> Self {
        Self {
            due_at_ms: Some(due_at_ms),
            ..Self::default()
        }
    }
    pub fn every(self, every_ms: u64) -> Self {
        Self {
            recur: Some(Recur::Every { every_ms }),
            ..self
        }
    }
    pub fn cron(self, cron: &str, offset_minutes: i16) -> Self {
        Self {
            recur: Some(Recur::Cron {
                cron: cron.to_owned(),
                offset_minutes,
            }),
            ..self
        }
    }
    pub fn retry(self, max_attempts: u64, backoff_ms: u64) -> Self {
        Self {
            retry: Some(Retry {
                max_attempts,
                backoff_ms,
            }),
            ..self
        }
    }
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn check(&self) -> Result<(), Rejection> {
        self.recur
            .as_ref()
            .map_or(Ok(()), |r| r.check(self.due_at_ms))
            .and(self.retry.as_ref().map_or(Ok(()), Retry::check))
            .map_err(|invalid| Rejection::Tasks(Refusal::Schedule(invalid)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Occurrence {
    pub series: TaskId,
    pub slot: u64,
}

pub fn occurrence(series: &TaskId, slot: u64) -> TaskId {
    TaskId(format!("{series}@{slot}"))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Need {
    Task(TaskId),
    Key(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Planned {
    pub key: String,
    pub parent: Option<Need>,
    pub spec: String,
    pub labels: BTreeMap<String, String>,
    pub needs: Vec<Need>,
    #[serde(default, skip_serializing_if = "Terms::is_default")]
    pub terms: Terms,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "act", rename_all = "snake_case")]
pub enum TaskOp {
    Block {
        task: TaskId,
        claim: Option<ClaimId>,
        kind: String,
        reason: String,
    },
    Unblock {
        task: TaskId,
    },
    Reopen {
        task: TaskId,
    },
    Assign {
        task: TaskId,
        to: Option<String>,
    },
    Batch {
        name: TaskId,
        tasks: Vec<Planned>,
    },
}

impl TaskOp {
    pub const fn task(&self) -> &TaskId {
        match self {
            Self::Block { task, .. }
            | Self::Unblock { task }
            | Self::Reopen { task }
            | Self::Assign { task, .. } => task,
            Self::Batch { name, .. } => name,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    Assigned(String),
    Blocked,
    NotBlocked,
    NotFailed,
    EmptyBatch,
    TooLarge(usize),
    DuplicateKey(String),
    UnknownKey(String),
    Cycle(String),
    Duplicate,
    NotDue(u64),
    Schedule(Invalid),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Moved {
    Blocked {
        kind: String,
        reason: String,
        ended: Option<ClaimId>,
    },
    Unblocked,
    Reopened,
    Assigned {
        to: Option<String>,
    },
    Retrying {
        error: String,
        due_at_ms: u64,
    },
}

pub fn acts_for(by: &str, assignee: &str) -> bool {
    Actor::parse(by).is_ok_and(|by| Actor::parse(assignee).is_ok_and(|to| to.covers(&by)))
}

pub fn member(name: &TaskId, key: &str) -> TaskId {
    TaskId(format!("{name}/{key}"))
}

pub fn resolve(name: &TaskId, tasks: &[Planned]) -> Vec<NewTask> {
    let id = |need: &Need| match need {
        Need::Task(task) => task.clone(),
        Need::Key(key) => member(name, key),
    };
    tasks
        .iter()
        .map(|p| NewTask {
            id: member(name, &p.key),
            parent: p.parent.as_ref().map(id),
            spec: p.spec.clone(),
            labels: p.labels.clone(),
            needs: p.needs.iter().map(id).collect(),
            terms: p.terms.clone(),
        })
        .collect()
}

fn cyclic(at: usize, edges: &[Vec<usize>], marks: &mut [u8]) -> bool {
    if marks[at] != 0 {
        return marks[at] == 1;
    }
    marks[at] = 1;
    let found = edges[at].iter().any(|&n| cyclic(n, edges, marks));
    marks[at] = 2;
    found
}

impl Task {
    fn new(spec: &NewTask, series: TaskId) -> Self {
        Self {
            spec: spec.clone(),
            phase: Phase::Open,
            attempts: 0,
            replies: Vec::new(),
            assignee: spec.terms.assignee.clone(),
            rank: None,
            due_at_ms: spec.terms.due_at_ms,
            occurrence: spec
                .terms
                .recur
                .as_ref()
                .and(spec.terms.due_at_ms)
                .map(|slot| Occurrence { series, slot }),
            cap: None,
        }
    }

    pub fn finished(&self) -> bool {
        match &self.phase {
            Phase::Failed { .. } => self.spec.terms.on_fail == OnFail::Cascade,
            phase => phase.terminal(),
        }
    }

    fn cascades(&self) -> bool {
        self.spec.terms.on_fail == OnFail::Cascade || mutated(Mutation::FailIgnoresPolicy)
    }
}

impl Fold {
    pub(crate) fn dooms(&self, above: &TaskId) -> bool {
        self.tasks.get(above).is_some_and(|t| match t.phase {
            Phase::Cancelled { .. } => true,
            Phase::Failed { .. } => t.cascades(),
            _ => false,
        })
    }

    pub(crate) fn cascades(&self, id: &TaskId) -> bool {
        self.tasks.get(id).is_some_and(|t| t.cascades())
    }

    pub fn admits(&self, task: &TaskId, actor: &str) -> Result<(), Rejection> {
        match self.tasks.get(task).and_then(|t| t.assignee.as_ref()) {
            Some(to) if !acts_for(actor, to) && !mutated(Mutation::ClaimIgnoresAssignee) => {
                Err(Rejection::Tasks(Refusal::Assigned(to.clone())))
            }
            _ => Ok(()),
        }
    }

    pub(crate) fn assigned(&self, by: &str, op: &Op) -> Result<(), Rejection> {
        match op {
            Op::Claim { task, .. } => self.admits(task, by),
            _ => Ok(()),
        }
    }

    pub fn until(&self, task: &TaskId, claim: &ClaimId) -> Option<u64> {
        match self.tasks.get(task).map(|t| &t.phase) {
            Some(Phase::Claimed {
                claim: held,
                until_ms,
                ..
            }) if held == claim => Some(*until_ms),
            _ => None,
        }
    }

    pub fn pick(
        &self,
        actor: &str,
        labels: &BTreeMap<String, String>,
        at_ms: u64,
    ) -> Option<&TaskId> {
        self.spread(actor, labels, at_ms, 1)
    }

    pub fn spread(
        &self,
        actor: &str,
        labels: &BTreeMap<String, String>,
        at_ms: u64,
        width: usize,
    ) -> Option<&TaskId> {
        let me = Actor::parse(actor).ok()?;
        let sets = labels
            .iter()
            .map(|(k, v)| self.labelled.get(k).and_then(|m| m.get(v)))
            .collect::<Option<Vec<_>>>()?;
        let source = sets
            .into_iter()
            .min_by_key(|ids| ids.len())
            .unwrap_or(&self.live);
        let (mut tier, mut head) = (None, Vec::<(usize, &TaskId)>::new());
        for id in source {
            let (Some(task), Some(posted)) = (self.tasks.get(id), self.posted.get(id)) else {
                continue;
            };
            if !labels
                .iter()
                .all(|(k, v)| task.spec.labels.get(k) == Some(v))
                || task.spec.terms.intent.is_goal()
                || self.claimable(id, at_ms).is_err()
                || self.admits(id, actor).is_err()
                || !self.access.may(&me, &id.0, Can::Label)
            {
                continue;
            }
            let rank = task.rank.filter(|_| !mutated(Mutation::NextIgnoresRank));
            let key = if width > 1 && mutated(Mutation::SpreadIgnoresTier) {
                (false, None, false)
            } else {
                (
                    rank.is_none(),
                    rank,
                    task.assignee.is_none() && !mutated(Mutation::NextIgnoresAssignee),
                )
            };
            match tier.as_ref().map(|held| key.cmp(held)) {
                Some(Ordering::Greater) => continue,
                Some(Ordering::Equal) => {}
                _ => {
                    tier = Some(key);
                    head.clear();
                }
            }
            let at = head.partition_point(|(h, _)| h < posted);
            if at < width {
                head.insert(at, (*posted, id));
                head.truncate(width);
            }
        }
        let salt = |id: &TaskId| {
            let mut h = DefaultHasher::new();
            (actor, id).hash(&mut h);
            h.finish()
        };
        head.into_iter()
            .map(|(_, id)| id)
            .min_by_key(|id| if width > 1 { salt(id) } else { 0 })
    }

    pub(crate) fn check_tasks(&self, at_ms: u64, op: &TaskOp) -> Result<(), Rejection> {
        if let TaskOp::Batch { name, tasks } = op {
            return self.check_batch(name, tasks);
        }
        let task = self.tasks.get(op.task()).ok_or(Rejection::UnknownTask)?;
        let now = self.now_ms.max(at_ms);
        match op {
            TaskOp::Block { claim, .. } => {
                task.may(Act::Block, now)?;
                match (&task.phase, claim) {
                    (Phase::Claimed { claim: held, .. }, Some(c)) if held == c => Ok(()),
                    (_, Some(_)) => Err(Rejection::NotHolder),
                    (
                        Phase::Claimed {
                            claim, until_ms, ..
                        },
                        None,
                    ) if *until_ms > now => Err(Rejection::Held {
                        claim: claim.clone(),
                        until_ms: *until_ms,
                    }),
                    (_, None) => Ok(()),
                }
            }
            TaskOp::Unblock { .. } if mutated(Mutation::UnblockAnything) => Ok(()),
            TaskOp::Reopen { .. } if mutated(Mutation::ReopenAnything) => Ok(()),
            TaskOp::Unblock { .. } => task.may(Act::Unblock, now).map(drop),
            TaskOp::Reopen { .. } => task.may(Act::Reopen, now).map(drop),
            TaskOp::Assign { .. } => ensure(!task.finished(), Rejection::Terminal),
            TaskOp::Batch { .. } => Ok(()),
        }
    }

    fn check_batch(&self, name: &TaskId, tasks: &[Planned]) -> Result<(), Rejection> {
        let refuse = Rejection::Tasks;
        ensure(!tasks.is_empty(), refuse(Refusal::EmptyBatch))?;
        ensure(tasks.len() <= BATCH, refuse(Refusal::TooLarge(tasks.len())))?;
        let mut keys = BTreeMap::new();
        for (i, p) in tasks.iter().enumerate() {
            ensure_with(keys.insert(p.key.as_str(), i).is_none(), || {
                refuse(Refusal::DuplicateKey(p.key.clone()))
            })?;
            ensure(
                !self.tasks.contains_key(&member(name, &p.key)),
                Rejection::Exists,
            )?;
            p.terms.check()?;
        }
        let mut edges = vec![Vec::new(); tasks.len()];
        for (i, p) in tasks.iter().enumerate() {
            match &p.parent {
                Some(Need::Task(parent)) if !self.tasks.contains_key(parent) => {
                    return Err(Rejection::UnknownParent(parent.clone()));
                }
                Some(Need::Key(k)) if keys.get(k.as_str()).is_none_or(|&at| at >= i) => {
                    return Err(refuse(Refusal::UnknownKey(k.clone())));
                }
                _ => {}
            }
            for need in &p.needs {
                match need {
                    Need::Task(t) if !self.tasks.contains_key(t) => {
                        return Err(Rejection::UnknownNeed(t.clone()));
                    }
                    Need::Task(_) => {}
                    Need::Key(k) => match keys.get(k.as_str()) {
                        Some(&at) => edges[i].push(at),
                        None => return Err(refuse(Refusal::UnknownKey(k.clone()))),
                    },
                }
            }
        }
        if mutated(Mutation::BatchIgnoresCycles) {
            return Ok(());
        }
        let mut marks = vec![0; tasks.len()];
        match (0..tasks.len()).find(|&at| cyclic(at, &edges, &mut marks)) {
            Some(at) => Err(refuse(Refusal::Cycle(tasks[at].key.clone()))),
            None => Ok(()),
        }
    }

    pub(crate) fn place(&mut self, seq: u64, event: &Event, task: &NewTask, series: TaskId) {
        if let Some(parent) = &task.parent {
            self.children
                .entry(parent.clone())
                .or_default()
                .insert(task.id.clone());
        }
        for need in &task.needs {
            self.dependents
                .entry(need.clone())
                .or_default()
                .insert(task.id.clone());
        }
        self.tasks
            .insert(task.id.clone(), Box::new(Task::new(task, series)));
        self.record(seq, event, &task.id, Change::Posted);
    }

    pub(crate) fn scheduled(
        &self,
        id: &TaskId,
        now_ms: u64,
        outcome: &Outcome,
    ) -> Result<Option<u64>, Rejection> {
        let refuse = |invalid| Rejection::Tasks(Refusal::Schedule(invalid));
        let task = self.tasks.get(id).ok_or(Rejection::UnknownTask)?;
        if let (Outcome::Failed(_), Some(retry)) = (outcome, &task.spec.terms.retry)
            && task.attempts < retry.max_attempts
        {
            let delay = retry
                .delay(task.attempts.max(1))
                .ok_or(refuse(Invalid::Overflow))?;
            return now_ms
                .checked_add(delay)
                .ok_or(refuse(Invalid::Overflow))
                .map(Some);
        }
        if let (Some(recur), Some(occ)) = (&task.spec.terms.recur, &task.occurrence) {
            recur.next_after(occ.slot).map_err(refuse)?;
        }
        Ok(None)
    }

    pub(crate) fn recur(&mut self, seq: u64, event: &Event, id: &TaskId) {
        let Some(task) = self.tasks.get(id).filter(|t| t.finished()) else {
            return;
        };
        let (Some(recur), Some(Occurrence { series, slot })) =
            (&task.spec.terms.recur, &task.occurrence)
        else {
            return;
        };
        let after = if mutated(Mutation::RecurrenceSkipsOnRestart) {
            (*slot).max(self.now_ms)
        } else {
            *slot
        };
        let Ok(next) = recur.next_after(after) else {
            return;
        };
        let series = series.clone();
        let (next, next_id) = if mutated(Mutation::DueFiresTwice) {
            (*slot, TaskId(format!("{series}@{slot}.{seq}")))
        } else {
            (next, occurrence(&series, next))
        };
        if self.tasks.contains_key(&next_id) {
            return;
        }
        let mut spec = task.spec.clone();
        spec.id = next_id;
        spec.terms.due_at_ms = Some(next);
        self.place(seq, event, &spec, series);
        self.cancel_if_doomed(seq, event, &spec, false);
    }

    pub(crate) fn steer(&mut self, seq: u64, event: &Event, op: &TaskOp) {
        let (id, now) = (op.task().clone(), self.now_ms);
        let change = match op {
            TaskOp::Batch { name, tasks } => {
                assert!(tasks.len() <= BATCH, "a checked batch fits one write");
                let placed = resolve(name, tasks);
                for task in &placed {
                    self.place(seq, event, task, task.id.clone());
                }
                for task in &placed {
                    self.cancel_if_doomed(seq, event, task, true);
                }
                return;
            }
            TaskOp::Block { kind, reason, .. } => {
                let Some(task) = self.tasks.get_mut(&id) else {
                    return;
                };
                let ended = match &task.phase {
                    Phase::Claimed { claim, .. } => Some(claim.clone()),
                    _ => None,
                };
                let (kind, reason) = (kind.clone(), reason.clone());
                if let Err(illegal) = task.enter(
                    Phase::Blocked {
                        kind: kind.clone(),
                        reason: reason.clone(),
                    },
                    now,
                ) {
                    self.refused = Some(illegal);
                    return;
                }
                Moved::Blocked {
                    kind,
                    reason,
                    ended,
                }
            }
            TaskOp::Unblock { .. } | TaskOp::Reopen { .. } => {
                if !self.enter(&id, Phase::Open, None, now) {
                    return;
                }
                if matches!(op, TaskOp::Reopen { .. }) {
                    Moved::Reopened
                } else {
                    Moved::Unblocked
                }
            }
            TaskOp::Assign { to, .. } => {
                if let Some(task) = self.tasks.get_mut(&id) {
                    task.assignee.clone_from(to);
                }
                Moved::Assigned { to: to.clone() }
            }
        };
        self.record(seq, event, &id, Change::Tasks(change));
    }
}
