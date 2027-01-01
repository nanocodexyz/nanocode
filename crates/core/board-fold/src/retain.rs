use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::sim::{Mutation, mutated};
use crate::{Change, Entry, EventId, Fold, Op, Phase, TaskId, prune_set};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retain {
    pub settled: usize,
    pub entries: usize,
    #[serde(default)]
    pub only: Option<(String, String)>,
    #[serde(default)]
    pub events: usize,
    #[serde(default)]
    pub gone: usize,
    #[serde(default)]
    pub label_events: Option<(String, String, usize)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retention {
    policy: Option<Retain>,
    base: usize,
    evicted: u64,
    #[serde(with = "crate::pairs")]
    settled: BTreeMap<TaskId, u64>,
    order: BTreeSet<(u64, TaskId)>,
    #[serde(with = "crate::pairs")]
    events: BTreeMap<TaskId, Vec<EventId>>,
    #[serde(with = "crate::pairs")]
    minted: BTreeMap<String, u64>,
    #[serde(with = "crate::pairs")]
    posted: BTreeMap<TaskId, usize>,
    gone: BTreeSet<TaskId>,
    #[serde(default)]
    gone_order: VecDeque<(usize, TaskId)>,
    #[serde(default)]
    keep: Vec<String>,
    #[serde(default, with = "crate::pairs")]
    kept: BTreeMap<TaskId, Evicted>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evicted {
    pub labels: BTreeMap<String, String>,
    pub parent: Option<TaskId>,
}

impl Retention {
    pub const fn new() -> Self {
        Self {
            policy: None,
            base: 0,
            evicted: 0,
            settled: BTreeMap::new(),
            order: BTreeSet::new(),
            events: BTreeMap::new(),
            minted: BTreeMap::new(),
            posted: BTreeMap::new(),
            gone: BTreeSet::new(),
            gone_order: VecDeque::new(),
            keep: Vec::new(),
            kept: BTreeMap::new(),
        }
    }

    pub(crate) fn gone(&self, task: &TaskId) -> bool {
        self.gone.contains(task)
    }
    pub(crate) fn minted(&self, writer: &str) -> u64 {
        self.minted.get(writer).copied().unwrap_or(0)
    }
    pub(crate) const fn base(&self) -> usize {
        self.base
    }

    fn gone_limit(&self) -> usize {
        if mutated(Mutation::GoneUnbounded) {
            0
        } else {
            self.policy.as_ref().map_or(0, |p| p.gone)
        }
    }

    fn track(&mut self, id: &TaskId, event: &EventId) {
        let list = self.events.entry(id.clone()).or_default();
        if list.last() != Some(event) {
            list.push(event.clone());
        }
    }

    fn shed_gone(&mut self) {
        let keep = self.gone_limit();
        if keep == 0 {
            return;
        }
        while self.gone_order.len() > keep
            && self
                .gone_order
                .front()
                .is_some_and(|(post, _)| *post < self.base)
        {
            if let Some((_, old)) = self.gone_order.pop_front() {
                self.gone.remove(&old);
                self.kept.remove(&old);
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Holding {
    pub tasks: BTreeMap<(String, &'static str), usize>,
    pub entries: usize,
    pub seen: usize,
    pub tracked: usize,
    pub said: usize,
    pub settled: usize,
    pub gone: usize,
    pub minted: usize,
}

impl Holding {
    pub fn records(&self) -> usize {
        self.tasks.values().sum::<usize>() + self.entries + self.seen + self.said
    }
}

impl Fold {
    pub fn retaining(policy: Retain) -> Self {
        let mut fold = Self::new();
        fold.retention.policy = Some(policy);
        fold
    }

    pub fn set_retain(&mut self, policy: Option<Retain>) {
        let (had, some) = (self.retention.policy.is_some(), policy.is_some());
        self.retention.policy = policy;
        if !some || had {
            return;
        }
        self.retention.events.clear();
        let mut settled = BTreeMap::new();
        for entry in &self.entries {
            self.retention.track(&entry.task, &entry.event);
            if entry.change.terminal() {
                settled.insert(entry.task.clone(), entry.seq);
            }
        }
        self.retention.settled.clear();
        self.retention.order.clear();
        for (id, seq) in settled {
            if self.tracked(&id) {
                self.retention.order.insert((seq, id.clone()));
                self.retention.settled.insert(id, seq);
            }
        }
    }

    pub const fn retain(&self) -> Option<&Retain> {
        self.retention.policy.as_ref()
    }
    pub fn keep_labels(&mut self, keys: &[&str]) {
        self.retention.keep = keys.iter().map(|&k| k.to_owned()).collect();
    }
    pub fn kept_labels(&self) -> &[String] {
        &self.retention.keep
    }
    pub fn gone(&self, task: &TaskId) -> bool {
        self.retention.gone(task)
    }
    pub fn evicted_tasks(&self) -> impl Iterator<Item = (&TaskId, &Evicted)> + '_ {
        self.retention.kept.iter()
    }
    pub const fn entries_base(&self) -> usize {
        self.retention.base
    }
    pub const fn entry_count(&self) -> usize {
        self.retention.base + self.entries.len()
    }
    pub fn entries_since(&self, count: usize) -> &[Entry] {
        self.entries
            .get(count.saturating_sub(self.retention.base)..)
            .unwrap_or(&[])
    }
    pub const fn evicted(&self) -> u64 {
        self.retention.evicted
    }
    pub fn settled_count(&self) -> usize {
        self.retention.settled.len()
    }

    pub(crate) fn heard(&mut self, event: &EventId, op: &Op) {
        if self.retention.policy.is_some()
            && let Some(task) = op.task()
            && self.tasks.contains_key(task)
        {
            self.retention.track(task, event);
        }
    }

    pub(crate) fn retained(&mut self, from: usize, seq: u64) {
        if self.retention.policy.is_none() {
            return;
        }
        let touched: Vec<_> = self
            .entries_since(from)
            .iter()
            .map(|e| (e.task.clone(), e.event.clone()))
            .collect();
        for (id, event) in touched {
            if self.tasks.contains_key(&id) {
                self.retention.track(&id, &event);
            }
            self.settle(seq, &id);
            self.cap(&id);
        }
        self.evict();
    }

    fn drop_events(&mut self, events: impl IntoIterator<Item = EventId>) {
        for event in events {
            self.seen.remove(&event);
            if let Some((writer, count)) = event.0.rsplit_once('.')
                && let Ok(count) = count.parse::<u64>()
            {
                let floor = self.retention.minted.entry(writer.to_owned()).or_default();
                *floor = (*floor).max(count);
            }
        }
    }

    fn cap(&mut self, id: &TaskId) {
        let keep = self.events_kept(id);
        if keep == 0 || mutated(Mutation::EventsUncapped) {
            return;
        }
        let Some(list) = self.retention.events.get_mut(id) else {
            return;
        };
        let over = list.len().saturating_sub(keep);
        if over == 0 {
            return;
        }
        let dropped: Vec<_> = list.drain(..over).collect();
        self.drop_events(dropped);
        if let Some(task) = self.tasks.get_mut(id) {
            let over = task.replies.len().saturating_sub(keep);
            task.replies.drain(..over);
        }
        if !self.mirror.holds(id) {
            self.said.trim(&id.0, keep);
        }
    }

    fn events_kept(&self, id: &TaskId) -> usize {
        let Some(policy) = self.retention.policy.as_ref() else {
            return 0;
        };
        let few = policy.label_events.as_ref().and_then(|(k, v, few)| {
            let labelled = self
                .tasks
                .get(id)
                .is_some_and(|t| t.spec.labels.get(k) == Some(v));
            (labelled && *few > 0).then_some(*few)
        });
        match (policy.events, few) {
            (0, Some(few)) => few,
            (events, Some(few)) => events.min(few),
            (events, None) => events,
        }
    }

    fn settle(&mut self, seq: u64, id: &TaskId) {
        let tracked = self.tracked(id);
        let r = &mut self.retention;
        match (tracked, r.settled.get(id).copied()) {
            (true, None) => {
                r.settled.insert(id.clone(), seq);
                r.order.insert((seq, id.clone()));
            }
            (false, Some(at)) => {
                r.settled.remove(id);
                r.order.remove(&(at, id.clone()));
            }
            _ => {}
        }
    }

    fn tracked(&self, id: &TaskId) -> bool {
        let only = self.retention.policy.as_ref().and_then(|p| p.only.as_ref());
        self.tasks.get(id).is_some_and(|t| {
            t.phase.terminal() && only.is_none_or(|(k, v)| t.spec.labels.get(k) == Some(v))
        })
    }

    fn evictable(&self, id: &TaskId) -> bool {
        let Some(task) = self.tasks.get(id) else {
            return false;
        };
        let goal_parent = task.spec.parent.as_ref().is_some_and(|p| {
            self.intents.holds_goal(p) && self.tasks.get(p).is_some_and(|t| !t.phase.terminal())
        });
        task.phase.terminal()
            && task.spec.terms.recur.is_none()
            && !goal_parent
            && self.children.get(id).is_none_or(BTreeSet::is_empty)
            && self.dependents.get(id).is_none_or(BTreeSet::is_empty)
            && !self.mirror.holds(id)
            && !self.marks.lanes_hold(id)
            && !self.steers.holds(id)
    }

    fn evict(&mut self) {
        let Some(policy) = self.retention.policy.clone() else {
            return;
        };
        let over = self.retention.settled.len().saturating_sub(policy.settled);
        if over > 0 {
            let doomed: Vec<_> = self
                .retention
                .order
                .iter()
                .filter(|(_, id)| self.evictable(id))
                .take(over)
                .map(|(_, id)| id.clone())
                .collect();
            for id in doomed {
                self.forget(&id);
            }
        }
        self.trim(policy.entries);
    }

    fn forget(&mut self, id: &TaskId) {
        let Some(task) = self.tasks.remove(id) else {
            return;
        };
        let post = self
            .posted
            .get(id)
            .or_else(|| self.retention.posted.get(id))
            .copied()
            .unwrap_or(0);
        for (key, value) in &task.spec.labels {
            if let Some(values) = self.labelled.get_mut(key) {
                prune_set(values, value, id);
                if values.is_empty() {
                    self.labelled.remove(key);
                }
            }
        }
        self.live.remove(id);
        if let Some(parent) = &task.spec.parent {
            prune_set(&mut self.children, parent, id);
        }
        self.children.remove(id);
        for need in &task.spec.needs {
            prune_set(&mut self.dependents, need, id);
        }
        self.dependents.remove(id);
        self.posted.remove(id);
        self.retention.posted.remove(id);
        self.access.forget(id);
        self.mirror.forget(id);
        self.said.forget(&id.0);
        self.intents.forget(id, task.spec.parent.as_ref());
        if let Some(at) = self.retention.settled.remove(id) {
            self.retention.order.remove(&(at, id.clone()));
        }
        let events = self.retention.events.remove(id).unwrap_or_default();
        self.drop_events(events);
        let r = &mut self.retention;
        r.evicted += 1;
        if !r.keep.is_empty() {
            let labels = r
                .keep
                .iter()
                .filter_map(|k| task.spec.labels.get_key_value(k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            r.kept.insert(
                id.clone(),
                Evicted {
                    labels,
                    parent: task.spec.parent.clone(),
                },
            );
        }
        if r.gone_limit() == 0 {
            r.gone.insert(id.clone());
            return;
        }
        if r.gone_order.len() < r.gone.len() {
            r.gone_order = r.gone.iter().map(|id| (0, id.clone())).collect();
        }
        if r.gone.insert(id.clone()) {
            r.gone_order.push_back((post, id.clone()));
        }
        r.shed_gone();
    }

    fn trim(&mut self, max: usize) {
        let over = self.entries.len().saturating_sub(max);
        if over == 0 {
            return;
        }
        let base = self.retention.base;
        for (i, entry) in self.entries[..over].iter().enumerate() {
            if entry.change == Change::Posted && self.posted.get(&entry.task) == Some(&(base + i)) {
                self.retention.posted.insert(entry.task.clone(), base + i);
            }
        }
        self.entries.drain(..over);
        self.retention.base += over;
        self.retention.shed_gone();
    }

    pub(crate) fn restored_posts(&self) -> BTreeMap<TaskId, usize> {
        let base = self.retention.base;
        let mut posted = self.retention.posted.clone();
        for (i, entry) in self.entries.iter().enumerate() {
            if entry.change == Change::Posted && self.tasks.contains_key(&entry.task) {
                posted.entry(entry.task.clone()).or_insert(base + i);
            }
        }
        posted
    }

    pub(crate) fn restore_retention(&mut self) {
        if mutated(Mutation::EvictionDiffersByReplica)
            && let Some((at, id)) = self.retention.order.iter().next_back().cloned()
        {
            self.retention.order.remove(&(at, id.clone()));
            self.retention.order.insert((0, id.clone()));
            self.retention.settled.insert(id, 0);
        }
    }

    pub fn holding(&self) -> Holding {
        let mut tasks = BTreeMap::new();
        for (id, task) in &self.tasks {
            let kind =
                task.spec.labels.get("kind").cloned().unwrap_or_else(|| {
                    id.0.split([':', '/']).next().unwrap_or_default().to_owned()
                });
            let stage = match &task.phase {
                Phase::Open => "open",
                Phase::Claimed { until_ms, .. } if *until_ms > self.now_ms => "held",
                Phase::Claimed { .. } => "lapsed",
                Phase::Done { .. } => "done",
                Phase::Failed { .. } => "failed",
                Phase::Cancelled { .. } => "cancelled",
                Phase::Blocked { .. } => "blocked",
            };
            *tasks.entry((kind, stage)).or_default() += 1;
        }
        Holding {
            tasks,
            entries: self.entries.len(),
            seen: self.seen.len(),
            tracked: self.retention.events.values().map(Vec::len).sum(),
            said: self.said.len(),
            settled: self.retention.settled.len(),
            gone: self.retention.gone.len(),
            minted: self.retention.minted.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::access::{Can, Grant, Who};
    use crate::tasks::Terms;
    use crate::{Event, EventId, Fold, NewTask, Op, Rejection, Retain, TaskId};

    fn policy(settled: usize, entries: usize) -> Retain {
        Retain {
            settled,
            entries,
            only: None,
            events: 0,
            gone: 0,
            label_events: None,
        }
    }

    fn write(fold: &mut Fold, minted: &mut u64, op: Op) -> Result<u64, Rejection> {
        *minted += 1;
        let id = EventId(format!("user:lead.{minted}"));
        let body = serde_json::to_string(&Event {
            id: id.clone(),
            by: "user:lead".to_owned(),
            at_ms: *minted,
            op,
        })
        .expect("an event encodes");
        fold.apply(fold.next(), &body).expect("the row applies");
        fold.outcome(&id).cloned().expect("an outcome")
    }

    fn post(id: &str, kind: &str) -> Op {
        Op::Post {
            task: NewTask {
                id: TaskId(id.to_owned()),
                parent: None,
                spec: id.to_owned(),
                labels: BTreeMap::from([("kind".to_owned(), kind.to_owned())]),
                needs: Vec::new(),
                terms: Terms::default(),
            },
        }
    }

    fn cancel(id: &str) -> Op {
        Op::Cancel {
            task: TaskId(id.to_owned()),
            reason: "done".to_owned(),
        }
    }

    fn board(policy: Retain, tasks: usize) -> Fold {
        let mut fold = Fold::retaining(policy);
        let mut minted = 0;
        assert!(write(&mut fold, &mut minted, Op::Charter {}).is_ok());
        let grant = Grant {
            who: vec![Who::Everyone],
            can: BTreeMap::from([("*".to_owned(), Can::ALL.to_vec())]),
        };
        assert!(write(&mut fold, &mut minted, Op::Grant { grant }).is_ok());
        for n in 0..tasks {
            let kind = if n % 2 == 0 { "land" } else { "thread" };
            let id = format!("t{n}");
            assert!(write(&mut fold, &mut minted, post(&id, kind)).is_ok());
            assert!(write(&mut fold, &mut minted, cancel(&id)).is_ok());
        }
        fold
    }

    #[test]
    fn an_open_task_keeps_its_newest_events_past_the_policy() {
        let mut fold = board(
            Retain {
                events: 4,
                ..policy(8, 1_000)
            },
            0,
        );
        let mut minted = 2;
        assert!(write(&mut fold, &mut minted, post("open", "thread")).is_ok());
        let posted = EventId(format!("user:lead.{minted}"));
        for n in 0..50 {
            let reply = Op::Reply {
                task: TaskId("open".to_owned()),
                body: format!("line {n}"),
            };
            assert!(write(&mut fold, &mut minted, reply).is_ok());
        }
        let task = fold
            .task(&TaskId("open".to_owned()))
            .expect("the open task stays");
        assert!(!task.phase.terminal());
        let bodies: Vec<&str> = task.replies.iter().map(|(_, b)| b.as_str()).collect();
        assert_eq!(bodies, ["line 46", "line 47", "line 48", "line 49"]);
        assert!(fold.outcome(&posted).is_none());
        assert!(
            fold.outcome(&EventId(format!("user:lead.{minted}")))
                .is_some()
        );
        assert_eq!(fold.minted("user:lead"), minted);
        assert_eq!(fold.said.replies_to("open"), 4);
        assert_eq!(Fold::restore(&fold.snapshot()).expect("restores"), fold);
    }

    #[test]
    fn a_labelled_task_keeps_fewer_events_open_and_settled() {
        let p = Retain {
            events: 6,
            label_events: Some(("kind".to_owned(), "land".to_owned(), 3)),
            ..policy(8, 1_000)
        };
        let mut fold = board(p, 0);
        let mut minted = 2;
        for (id, kind) in [("job", "land"), ("chat", "thread")] {
            assert!(write(&mut fold, &mut minted, post(id, kind)).is_ok());
            for n in 0..20 {
                let reply = Op::Reply {
                    task: TaskId(id.to_owned()),
                    body: format!("line {n}"),
                };
                assert!(write(&mut fold, &mut minted, reply).is_ok());
            }
        }
        let replies = |f: &Fold, id: &str| f.task(&TaskId(id.to_owned())).map(|t| t.replies.len());
        assert_eq!(replies(&fold, "job"), Some(3));
        assert_eq!(replies(&fold, "chat"), Some(6));
        assert_eq!(fold.holding().tracked, 9);
        assert!(write(&mut fold, &mut minted, cancel("job")).is_ok());
        assert!(
            fold.task(&TaskId("job".to_owned()))
                .expect("settled")
                .phase
                .terminal()
        );
        assert_eq!(fold.holding().tracked, 9);
        assert_eq!(fold.minted("user:lead"), minted);
        assert_eq!(Fold::restore(&fold.snapshot()).expect("restores"), fold);
    }

    #[test]
    fn evicts_the_oldest_settled_past_the_policy() {
        let mut fold = board(policy(3, 8), 20);
        assert_eq!(fold.tasks().len(), 3);
        assert!(fold.task(&TaskId("t19".to_owned())).is_some());
        assert!(fold.task(&TaskId("t0".to_owned())).is_none());
        assert_eq!(fold.evicted(), 17);
        assert!(fold.entries().len() <= 8);
        assert_eq!(
            fold.entry_count(),
            fold.entries_base() + fold.entries().len()
        );
        assert_eq!(Fold::restore(&fold.snapshot()).expect("restores"), fold);
        assert_eq!(
            Fold::restore(fold.snapshot_json().as_bytes()).expect("restores"),
            fold
        );
        let mut minted = 1_000;
        assert_eq!(
            write(&mut fold, &mut minted, post("t0", "land")),
            Err(Rejection::Exists)
        );
    }

    #[test]
    fn only_evicts_tasks_with_its_label() {
        let p = Retain {
            only: Some(("kind".to_owned(), "land".to_owned())),
            ..policy(2, 1_000)
        };
        let fold = board(p, 20);
        assert_eq!(
            fold.tasks()
                .values()
                .filter(|t| t.spec.labels["kind"] == "land")
                .count(),
            2
        );
        assert_eq!(fold.tasks().len(), 12);
    }
}
