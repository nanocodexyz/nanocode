use crate::{
    EventRow, LogQueryError, LogSource, LogTable, ProjectedBatch, QueryBounds, QueryResult,
    ReadOnlySql, RowSink, Scan, ScopeMeta, ScopeRow, SessionDelta, SessionSetup, TurnDelta,
    Visibility,
    select::{parse_websearch_query, score_weighted_parts},
    sim,
};
use nanocode_durability_core::{SqlDialect, StoreFuture};
use nanocode_sync::Atom;
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    sync::Arc,
};

#[derive(Clone, Default)]
struct Scoped {
    session: Option<SessionDelta>,
    turns: BTreeMap<String, TurnDelta>,
    events: BTreeMap<(i64, i32), EventRow>,
}

#[derive(Clone, Default)]
struct Snapshot {
    scopes: BTreeMap<String, ScopeRow>,
    data: BTreeMap<String, Arc<Scoped>>,
}

impl Snapshot {
    fn scoped(&mut self, scope: &str) -> &mut Scoped {
        Arc::make_mut(self.data.entry(scope.to_owned()).or_default())
    }
}

#[derive(Clone, Default)]
pub struct MemoryLogIndex {
    state: Arc<Atom<Snapshot>>,
}

impl MemoryLogIndex {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply(&self, batch: &ProjectedBatch) {
        if !batch.is_empty() {
            self.state.update(|snapshot| merge(snapshot, batch));
        }
    }

    pub fn set_scope_meta(&self, scope: &str, meta: ScopeMeta, updated_at_ms: i64) {
        self.state.update(|snapshot| {
            let row = snapshot
                .scopes
                .entry(scope.to_owned())
                .or_insert_with(|| ScopeRow {
                    scope: scope.to_owned(),
                    ..ScopeRow::default()
                });
            row.tenant.clone_from(&meta.tenant);
            row.kind.clone_from(&meta.kind);
            row.excluded = meta.excluded;
            row.updated_at_ms = row.updated_at_ms.max(updated_at_ms);
            if snapshot.data.contains_key(scope)
                && let Some(session) = snapshot.scoped(scope).session.as_mut()
            {
                session.tenant.clone_from(&meta.tenant);
                session.kind.clone_from(&meta.kind);
                session.excluded = meta.excluded;
            }
        });
    }

    #[must_use]
    pub fn search(
        &self,
        setup: &SessionSetup,
        query: &str,
        scope_filter: Option<&str>,
        tool_filter: Option<&str>,
        limit: u32,
    ) -> QueryResult {
        let parsed = parse_websearch_query(query);
        let snapshot = self.state.get();
        let allowed = visible_scopes(&snapshot, setup);
        let mut scored: Vec<(f32, i64, Vec<Option<String>>)> = Vec::new();
        for (scope, scoped) in &snapshot.data {
            if !allowed.contains(scope) || scope_filter.is_some_and(|t| scope != t) {
                continue;
            }
            for event in scoped.events.values() {
                if tool_filter.is_some_and(|t| event.tool != t) {
                    continue;
                }
                let score = score_weighted_parts(
                    &parsed,
                    &[event.tool.as_str(), event.kind.as_str()],
                    &[event.text.as_str()],
                    &[],
                );
                if score > 0.0 {
                    let row = [
                        event.scope.clone(),
                        event.turn_id.clone(),
                        event.seq.to_string(),
                        event.kind.clone(),
                        event.tool.clone(),
                        event.text.clone(),
                        event.at_ms.to_string(),
                    ];
                    scored.push((score, event.at_ms, row.into_iter().map(Some).collect()));
                }
            }
        }
        scored.sort_by(|l, r| r.0.total_cmp(&l.0).then_with(|| r.1.cmp(&l.1)));
        let cap = usize::try_from(limit).unwrap_or(usize::MAX);
        let truncated = scored.len() > cap;
        QueryResult {
            columns: ["scope", "turn_id", "seq", "kind", "tool", "text", "at_ms"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            rows: scored.into_iter().take(cap).map(|entry| entry.2).collect(),
            truncated,
        }
    }
}

impl ReadOnlySql for MemoryLogIndex {
    fn dialect(&self) -> SqlDialect {
        SqlDialect::Sqlite
    }

    fn query<'a>(
        &'a self,
        setup: &'a SessionSetup,
        bounds: QueryBounds,
        sql: &'a str,
        params: &'a [&'a str],
    ) -> StoreFuture<'a, Result<QueryResult, LogQueryError>> {
        Box::pin(crate::select(self, setup, bounds, sql, params))
    }
}

impl LogSource for MemoryLogIndex {
    fn scan<'a>(
        &'a self,
        setup: &'a SessionSetup,
        scan: Scan,
        sink: &'a mut dyn RowSink,
    ) -> StoreFuture<'a, Result<(), LogQueryError>> {
        Box::pin(async move {
            let snapshot = self.state.get();
            let allowed = visible_scopes(&snapshot, setup);
            scanned(&snapshot, &allowed, &scan, sink);
            Ok(())
        })
    }
}

const fn bool_str(v: bool) -> &'static str {
    if v { "true" } else { "false" }
}

fn scanned<'a>(
    snapshot: &'a Snapshot,
    allowed: &BTreeSet<String>,
    scan: &Scan,
    sink: &mut dyn RowSink,
) {
    let scope_ok = |scope: &str| {
        allowed.contains(scope) && scan.scope.as_deref().is_none_or(|wanted| wanted == scope)
    };
    let meta = |scope: &str| snapshot.scopes.get(scope);
    let tenant_of = |scope: &str, fallback: &'a str| -> &'a str {
        meta(scope).map_or(fallback, |s| s.tenant.as_str())
    };
    if scan.table == LogTable::Scopes {
        for r in snapshot.scopes.values().filter(|r| scope_ok(&r.scope)) {
            let updated = r.updated_at_ms.to_string();
            let cells = [&r.scope, &r.tenant, &r.kind, bool_str(r.excluded), &updated].map(Some);
            if !sink.row(&cells) {
                return;
            }
        }
        return;
    }
    for (scope, scoped) in snapshot.data.iter().filter(|(s, _)| scope_ok(s)) {
        match scan.table {
            LogTable::Scopes => {}
            LogTable::Sessions => {
                if let Some(r) = &scoped.session {
                    let sm = meta(scope);
                    let tenant = sm.map_or(r.tenant.as_str(), |s| s.tenant.as_str());
                    let kind = sm.map_or(r.kind.as_str(), |s| s.kind.as_str());
                    let excl = bool_str(sm.map_or(r.excluded, |s| s.excluded));
                    let (t, e) = (r.turn_count.to_string(), r.event_count.to_string());
                    let (f, u) = (r.first_at_ms.to_string(), r.updated_at_ms.to_string());
                    let cells = [
                        Some(r.scope.as_str()),
                        Some(tenant),
                        Some(kind),
                        Some(excl),
                        r.parent_scope.as_deref(),
                        Some(&r.title),
                        Some(&r.harness),
                        Some(&r.model),
                        Some(&t),
                        Some(&e),
                        Some(&f),
                        Some(&u),
                    ];
                    if !sink.row(&cells) {
                        return;
                    }
                }
            }
            LogTable::Turns => {
                for r in scoped.turns.values() {
                    let (seq, s, e) = (
                        r.seq.to_string(),
                        r.started_at_ms.to_string(),
                        r.ended_at_ms.to_string(),
                    );
                    let cells = [
                        r.scope.as_str(),
                        &r.turn_id,
                        tenant_of(scope, &r.tenant),
                        &seq,
                        &r.status,
                        &r.outcome,
                        &r.actor,
                        &r.prompt,
                        &r.response,
                        &s,
                        &e,
                    ]
                    .map(Some);
                    if !sink.row(&cells) {
                        return;
                    }
                }
            }
            LogTable::Events => {
                for r in scoped.events.values() {
                    let (seq, ord, at) = (
                        r.seq.to_string(),
                        r.ordinal.to_string(),
                        r.at_ms.to_string(),
                    );
                    let cells = [
                        r.scope.as_str(),
                        &seq,
                        &ord,
                        tenant_of(scope, &r.tenant),
                        &r.turn_id,
                        &r.kind,
                        &r.tool,
                        &r.call_id,
                        &r.status,
                        &r.text,
                        &r.payload,
                        &at,
                    ]
                    .map(Some);
                    if !sink.row(&cells) {
                        return;
                    }
                }
            }
        }
    }
}

fn merge(snapshot: &mut Snapshot, batch: &ProjectedBatch) {
    for (scope, row) in &batch.scopes {
        snapshot
            .scopes
            .entry(scope.clone())
            .and_modify(|e| e.updated_at_ms = e.updated_at_ms.max(row.updated_at_ms))
            .or_insert_with(|| row.clone());
    }
    let mut new_turns: BTreeMap<&str, i64> = BTreeMap::new();
    for ((scope, turn_id), delta) in &batch.turns {
        let count = new_turns.entry(scope.as_str()).or_insert(0);
        let turns = &mut snapshot.scoped(scope).turns;
        if let Some(existing) = turns.get_mut(turn_id) {
            merge_turn(existing, delta);
        } else {
            turns.insert(turn_id.clone(), delta.clone());
            *count += 1;
        }
    }
    let mut new_events: BTreeMap<&str, i64> = BTreeMap::new();
    for event in &batch.events {
        let count = new_events.entry(event.scope.as_str()).or_insert(0);
        if let Entry::Vacant(slot) = snapshot
            .scoped(&event.scope)
            .events
            .entry((event.seq, event.ordinal))
        {
            slot.insert(event.clone());
            *count += 1;
        }
    }
    for (scope, delta) in &batch.sessions {
        let mut adjusted = delta.clone();
        if !sim::mutated(sim::Mutation::ReplayNonIdempotent) {
            if let Some(&count) = new_turns.get(scope.as_str()) {
                adjusted.turn_count = count;
            }
            if let Some(&count) = new_events.get(scope.as_str()) {
                adjusted.event_count = count;
            }
        }
        let scoped = snapshot.scoped(scope);
        match &mut scoped.session {
            Some(existing) => merge_session(existing, &adjusted),
            None => scoped.session = Some(adjusted),
        }
    }
}

fn overwrite_non_empty(dst: &mut String, src: &String) {
    if !src.is_empty() {
        dst.clone_from(src);
    }
}

fn merge_session(existing: &mut SessionDelta, delta: &SessionDelta) {
    overwrite_non_empty(&mut existing.tenant, &delta.tenant);
    overwrite_non_empty(&mut existing.kind, &delta.kind);
    overwrite_non_empty(&mut existing.title, &delta.title);
    overwrite_non_empty(&mut existing.harness, &delta.harness);
    overwrite_non_empty(&mut existing.model, &delta.model);
    existing.excluded |= delta.excluded;
    if delta.parent_scope.is_some() {
        existing.parent_scope.clone_from(&delta.parent_scope);
    }
    existing.turn_count += delta.turn_count;
    existing.event_count += delta.event_count;
    if existing.first_at_ms == 0
        || (delta.first_at_ms > 0 && delta.first_at_ms < existing.first_at_ms)
    {
        existing.first_at_ms = delta.first_at_ms;
    }
    existing.updated_at_ms = existing.updated_at_ms.max(delta.updated_at_ms);
}

fn merge_turn(existing: &mut TurnDelta, delta: &TurnDelta) {
    if existing.seq == 0 {
        existing.seq = delta.seq;
    }
    overwrite_non_empty(&mut existing.status, &delta.status);
    overwrite_non_empty(&mut existing.outcome, &delta.outcome);
    overwrite_non_empty(&mut existing.actor, &delta.actor);
    overwrite_non_empty(&mut existing.prompt, &delta.prompt);
    if !delta.response.is_empty() {
        existing.response.push_str(&delta.response);
    }
    if existing.started_at_ms == 0 {
        existing.started_at_ms = delta.started_at_ms;
    }
    existing.ended_at_ms = existing.ended_at_ms.max(delta.ended_at_ms);
}

fn visible_scopes(snapshot: &Snapshot, setup: &SessionSetup) -> BTreeSet<String> {
    let visibility = Visibility::of(setup);
    snapshot
        .scopes
        .values()
        .filter(|row| visibility.allows(&row.tenant, &row.kind, row.excluded))
        .map(|row| row.scope.clone())
        .collect()
}
