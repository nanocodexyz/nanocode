use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use crate::{
    Committed, EventCursor, EventHit, EventHits, EventOrder, EventPage, EventQuery, EventRange,
    IndexedState, OwnedState, OwnerId, OwnerToken, StateCommit, StateCursor, StatePage, StateQuery,
    StateReader, StateStore, StateSummary, StoreError, StoreEvent, StoreFuture, StoreRecord,
    StoredEvent, StoredState, SummaryUpdate,
};

type Fut<'a, T> = StoreFuture<'a, Result<T, StoreError>>;

fn not_committed(msg: impl Into<String>) -> StoreError {
    StoreError::NotCommitted(msg.into())
}

struct Write {
    payload: String,
    records: Vec<StoreRecord>,
    events: Vec<StoreEvent>,
    summary: SummaryUpdate,
}

#[derive(Default)]
struct Tables {
    records: HashMap<(String, String), Arc<str>>,
    record_order: VecDeque<(String, String)>,
    states: HashMap<String, StoredState>,
    owners: HashMap<String, OwnerToken>,
    created: Vec<String>,
    events: HashMap<String, Vec<StoredEvent>>,
    next_event_seq: HashMap<String, u64>,
    summaries: HashMap<String, (u64, Option<StateSummary>)>,
    max_events: Option<usize>,
    max_records: Option<usize>,
}

impl Tables {
    fn acquire(&mut self, id: String, owner_id: OwnerId) -> Result<OwnedState, StoreError> {
        let fence = self
            .owners
            .get(&id)
            .map_or(Some(1), |o| o.fence().checked_add(1))
            .ok_or_else(|| not_committed("in-memory durability owner fence overflow"))?;
        let owner = OwnerToken::new(owner_id, fence);
        let prev = self.owners.insert(id.clone(), owner.clone());
        assert!(
            prev.is_none_or(|p| p.fence() < fence),
            "an acquire grants a fence past the previous owner's"
        );
        Ok(OwnedState {
            owner,
            state: self.states.get(&id).cloned().unwrap_or_default(),
        })
    }

    fn commit(
        &mut self,
        id: &str,
        owner: &OwnerToken,
        expected: u64,
        write: Write,
    ) -> Result<Committed, StoreError> {
        let Write {
            payload,
            records,
            events,
            summary,
        } = write;
        if self.owners.get(id) != Some(owner) {
            return Err(StoreError::Fenced);
        }
        let current = self.states.get(id).map_or(0, |s| s.revision);
        if current != expected {
            return Err(StoreError::Conflict {
                expected,
                actual: current,
            });
        }
        let revision = current
            .checked_add(1)
            .ok_or_else(|| not_committed("in-memory durability revision overflow"))?;
        let mut staged: HashMap<&str, &str> = HashMap::new();
        for r in records.iter().filter(|r| !r.value.is_empty()) {
            let retained = self
                .records
                .get(&(id.to_owned(), r.key.clone()))
                .map(|v| &**v)
                .or_else(|| staged.get(r.key.as_str()).copied());
            if retained.is_some_and(|v| v != r.value.as_str()) {
                return Err(not_committed(format!(
                    "durability record `{}` has conflicting content",
                    r.key
                )));
            }
            staged.insert(&r.key, r.value.as_str());
        }
        drop(staged);
        let first_event = self
            .next_event_seq
            .get(id)
            .copied()
            .or_else(|| self.events.get(id)?.last()?.seq.checked_add(1))
            .or(Some(1))
            .filter(|first| first.checked_add(events.len() as u64).is_some())
            .ok_or_else(|| not_committed("in-memory durability event sequence overflow"))?;
        for r in records {
            let key = (id.to_owned(), r.key);
            if r.value.is_empty() {
                self.records.remove(&key);
            } else if !self.records.contains_key(&key) {
                self.records.insert(key.clone(), r.value.into_arc());
                if let Some(limit) = self.max_records {
                    self.record_order.push_back(key);
                    while self.record_order.len() > limit {
                        if let Some(evicted) = self.record_order.pop_front() {
                            self.records.remove(&evicted);
                        }
                    }
                }
            }
        }
        let state = self.states.entry(id.to_owned()).or_default();
        if state.payload.is_none() {
            self.created.push(id.to_owned());
        }
        state.payload = Some(payload);
        state.revision = revision;
        let count = u64::try_from(events.len()).expect("an event count fits in u64");
        let stored = self.events.entry(id.to_owned()).or_default();
        stored.extend((first_event..).zip(events).map(|(seq, event)| StoredEvent {
            seq,
            revision,
            event,
        }));
        if count > 0 {
            self.next_event_seq
                .insert(id.to_owned(), first_event + count);
            if let Some(limit) = self.max_events
                && stored.len() > limit
            {
                stored.drain(..stored.len() - limit);
            }
        }
        assert!(
            count == 0 || stored.last().map(|l| l.seq) == Some(first_event + count - 1),
            "a commit's events take consecutive sequence numbers from its first"
        );
        match summary {
            SummaryUpdate::Unchanged => {}
            SummaryUpdate::Set(s) => {
                self.summaries.insert(id.to_owned(), (revision, Some(s)));
            }
            SummaryUpdate::Remove => {
                self.summaries.insert(id.to_owned(), (revision, None));
            }
        }
        Ok(Committed {
            revision,
            first_event: (count > 0).then_some(first_event),
        })
    }

    fn read_events(&self, id: &str, range: &EventRange) -> EventPage {
        if range.limit == 0 {
            return EventPage::default();
        }
        let events = self.events.get(id).map_or(&[][..], Vec::as_slice);
        let start = range
            .after
            .map_or(0, |a| events.partition_point(|e| e.seq <= a));
        let end = range
            .before
            .map_or(events.len(), |b| events.partition_point(|e| e.seq < b));
        let matching = events
            .get(start..end)
            .unwrap_or_default()
            .iter()
            .filter(|e| matches_kind(&range.kinds, &e.event));
        let take = range.limit.saturating_add(1);
        let mut page: Vec<&StoredEvent> = match range.order {
            EventOrder::Ascending => matching.take(take).collect(),
            EventOrder::Descending => matching.rev().take(take).collect(),
        };
        let more = page.len() > range.limit;
        page.truncate(range.limit);
        EventPage {
            next: more.then_some(()).and_then(|()| page.last()).map(|e| e.seq),
            events: page.into_iter().cloned().collect(),
        }
    }

    fn query_states(&self, q: &StateQuery) -> StatePage {
        if q.limit == 0 {
            return StatePage::default();
        }
        let after = q
            .after
            .as_ref()
            .map(|a| (a.updated_at_ms, a.state_id.as_str()));
        let states = self.summaries.iter().filter_map(|(id, (rev, s))| {
            let s = s.as_ref()?;
            let cursor = (s.updated_at_ms, id.as_str());
            let ok = after.is_none_or(|a| cursor < a)
                && matches_value(q.scope.as_ref(), s.scope.as_ref())
                && matches_value(q.parent.as_ref(), s.parent.as_ref())
                && q.attributes
                    .iter()
                    .all(|(k, v)| s.attributes.get(k) == Some(v))
                && (q.text.is_empty()
                    || matches_text(&q.text, s.title.as_deref())
                    || matches_text(&q.text, s.preview.as_deref())
                    || self.events.get(id).is_some_and(|ev| {
                        ev.iter()
                            .any(|e| matches_text(&q.text, e.event.text.as_deref()))
                    }));
            ok.then_some((cursor, (*rev, s)))
        });
        let (states, more) = newest(states, q.limit);
        let next = more
            .then_some(())
            .and_then(|()| states.last())
            .map(|((ms, id), _)| StateCursor {
                updated_at_ms: *ms,
                state_id: (*id).to_owned(),
            });
        StatePage {
            next,
            states: states
                .into_iter()
                .map(|((_, id), (revision, s))| IndexedState {
                    state_id: id.to_owned(),
                    revision,
                    summary: s.clone(),
                })
                .collect(),
        }
    }

    fn query_events(&self, q: &EventQuery) -> EventHits {
        if q.limit == 0 {
            return EventHits::default();
        }
        let after = q
            .after
            .as_ref()
            .map(|a| (a.at_ms, a.state_id.as_str(), a.seq));
        let hits = self
            .summaries
            .iter()
            .filter_map(|(id, (_, s))| Some((id, s.as_ref()?)))
            .filter(|(id, s)| {
                matches_value(q.state_id.as_ref(), Some(*id))
                    && matches_value(q.scope.as_ref(), s.scope.as_ref())
            })
            .flat_map(|(id, _)| {
                self.events
                    .get(id)
                    .into_iter()
                    .flatten()
                    .map(move |e| ((e.event.at_ms, id.as_str(), e.seq), e))
            })
            .filter(|(cursor, e)| {
                after.is_none_or(|a| *cursor < a)
                    && matches_kind(&q.kinds, &e.event)
                    && (q.text.is_empty() || matches_text(&q.text, e.event.text.as_deref()))
            });
        let (hits, more) = newest(hits, q.limit);
        let next = more
            .then_some(())
            .and_then(|()| hits.last())
            .map(|((at_ms, id, seq), _)| EventCursor {
                at_ms: *at_ms,
                state_id: (*id).to_owned(),
                seq: *seq,
            });
        EventHits {
            next,
            hits: hits
                .into_iter()
                .map(|((_, id, _), e)| EventHit {
                    state_id: id.to_owned(),
                    event: e.clone(),
                })
                .collect(),
        }
    }
}

fn newest<K: Ord, V>(items: impl Iterator<Item = (K, V)>, limit: usize) -> (Vec<(K, V)>, bool) {
    let mut page: Vec<(K, V)> = items.collect();
    let more = page.len() > limit;
    if more {
        page.select_nth_unstable_by(limit, |a, b| b.0.cmp(&a.0));
        page.truncate(limit);
    }
    page.sort_by(|a, b| b.0.cmp(&a.0));
    (page, more)
}

fn matches_value(expected: Option<&String>, actual: Option<&String>) -> bool {
    expected.is_none_or(|e| actual == Some(e))
}

fn matches_kind(kinds: &[String], event: &StoreEvent) -> bool {
    kinds.is_empty() || kinds.contains(&event.kind)
}

fn matches_text(patterns: &[String], text: Option<&str>) -> bool {
    text.is_some_and(|text| {
        patterns.iter().any(|p| {
            p.is_empty()
                || text
                    .as_bytes()
                    .windows(p.len())
                    .any(|w| w.eq_ignore_ascii_case(p.as_bytes()))
        })
    })
}

#[derive(Clone)]
pub struct MemoryStore {
    tables: nanocode_sync::Mailbox<Tables>,
    owned: bool,
}

impl MemoryStore {
    fn build(tables: Tables, owned: bool) -> crate::Result<Self> {
        Ok(Self {
            tables: nanocode_sync::Mailbox::new(tables),
            owned,
        })
    }

    pub fn new() -> crate::Result<Self> {
        Self::build(Tables::default(), false)
    }

    pub fn owned() -> crate::Result<Self> {
        Self::build(Tables::default(), true)
    }

    pub(crate) fn new_bounded(max_events: usize, max_records: usize) -> crate::Result<Self> {
        Self::build(
            Tables {
                max_events: Some(max_events),
                max_records: Some(max_records),
                ..Tables::default()
            },
            false,
        )
    }

    pub(crate) async fn forget_session(&self, state_id: &str) -> Result<(), StoreError> {
        let id = state_id.to_owned();
        self.tables
            .call(move |t| {
                t.states.remove(&id);
                t.owners.remove(&id);
                t.events.remove(&id);
                t.next_event_seq.remove(&id);
                t.summaries.remove(&id);
                t.created.retain(|s| s != &id);
                t.records.retain(|(s, _), _| s != &id);
                t.record_order.retain(|(s, _)| s != &id);
                Ok(())
            })
            .await
    }

    fn run<'a, T: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Tables) -> Result<T, StoreError> + Send + 'static,
    ) -> Fut<'a, T> {
        Box::pin(self.tables.call(job))
    }

    fn read_stored<'a>(&self, id: &str) -> Fut<'a, StoredState> {
        let id = id.to_owned();
        self.run(move |t| Ok(t.states.get(&id).cloned().unwrap_or_default()))
    }
}

impl StateStore for MemoryStore {
    fn owned_by_caller(&self) -> bool {
        self.owned
    }

    fn supports_events(&self) -> bool {
        true
    }

    fn supports_summaries(&self) -> bool {
        true
    }

    fn read_record<'a>(&'a mut self, id: &'a str, key: &'a str) -> Fut<'a, Option<String>> {
        let key = (id.to_owned(), key.to_owned());
        self.run(move |t| Ok(t.records.get(&key).map(|v| v.to_string())))
    }

    fn acquire<'a>(&'a mut self, id: &'a str, owner_id: OwnerId) -> Fut<'a, OwnedState> {
        let id = id.to_owned();
        self.run(move |t| t.acquire(id, owner_id))
    }

    fn replace<'a>(
        &'a mut self,
        id: &'a str,
        owner: &'a OwnerToken,
        expected: u64,
        payload: &'a str,
        records: &'a [StoreRecord],
    ) -> Fut<'a, u64> {
        let (id, owner) = (id.to_owned(), owner.clone());
        let write = Write {
            payload: payload.to_owned(),
            records: records.to_vec(),
            events: Vec::new(),
            summary: SummaryUpdate::Unchanged,
        };
        self.run(move |t| t.commit(&id, &owner, expected, write).map(|c| c.revision))
    }

    fn commit<'a>(
        &'a mut self,
        id: &'a str,
        owner: &'a OwnerToken,
        expected: u64,
        commit: StateCommit<'a>,
    ) -> Fut<'a, Committed> {
        let (id, owner) = (id.to_owned(), owner.clone());
        let write = Write {
            payload: commit.payload.to_owned(),
            records: commit.records.to_vec(),
            events: commit.events.to_vec(),
            summary: commit.summary.clone(),
        };
        self.run(move |t| t.commit(&id, &owner, expected, write))
    }

    fn peek<'a>(&'a mut self, id: &'a str) -> Fut<'a, StoredState> {
        self.read_stored(id)
    }

    fn list_states<'a>(&'a mut self, limit: usize) -> Fut<'a, Vec<String>> {
        self.run(move |t| Ok(t.created.iter().rev().take(limit).cloned().collect()))
    }

    fn owner<'a>(&'a mut self, id: &'a str) -> Fut<'a, Option<OwnerToken>> {
        let id = id.to_owned();
        self.run(move |t| Ok(t.owners.get(&id).cloned()))
    }
}

impl StateReader for MemoryStore {
    fn read_state<'a>(&'a mut self, id: &'a str) -> Fut<'a, StoredState> {
        self.read_stored(id)
    }

    fn read_records<'a>(
        &'a mut self,
        id: &'a str,
        keys: &'a [String],
    ) -> Fut<'a, Vec<Option<String>>> {
        let (id, keys) = (id.to_owned(), keys.to_vec());
        self.run(move |t| {
            Ok(keys
                .into_iter()
                .map(|k| t.records.get(&(id.clone(), k)).map(|v| v.to_string()))
                .collect())
        })
    }

    fn read_events<'a>(&'a mut self, id: &'a str, range: &'a EventRange) -> Fut<'a, EventPage> {
        let (id, range) = (id.to_owned(), range.clone());
        self.run(move |t| Ok(t.read_events(&id, &range)))
    }

    fn query_states<'a>(&'a mut self, query: &'a StateQuery) -> Fut<'a, StatePage> {
        let query = query.clone();
        self.run(move |t| Ok(t.query_states(&query)))
    }

    fn query_events<'a>(&'a mut self, query: &'a EventQuery) -> Fut<'a, EventHits> {
        let query = query.clone();
        self.run(move |t| Ok(t.query_events(&query)))
    }
}
