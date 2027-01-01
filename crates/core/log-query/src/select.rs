use crate::{LogQueryError, QueryBounds, QueryResult, SessionSetup, validate_readonly_sql};
use nanocode_durability_core::StoreFuture;
use nanocode_platform::{MaybeSend, MaybeSync};
use std::cmp::Ordering;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogTable {
    Scopes,
    Sessions,
    Turns,
    Events,
}

const SCOPES: &[&str] = &["scope", "tenant", "kind", "excluded", "updated_at_ms"];
const SESSIONS: &[&str] = &[
    "scope",
    "tenant",
    "kind",
    "excluded",
    "parent_scope",
    "title",
    "harness",
    "model",
    "turn_count",
    "event_count",
    "first_at_ms",
    "updated_at_ms",
];
const TURNS: &[&str] = &[
    "scope",
    "turn_id",
    "tenant",
    "seq",
    "status",
    "outcome",
    "actor",
    "prompt",
    "response",
    "started_at_ms",
    "ended_at_ms",
];
const EVENTS: &[&str] = &[
    "scope", "seq", "ordinal", "tenant", "turn_id", "kind", "tool", "call_id", "status", "text",
    "payload", "at_ms",
];

impl LogTable {
    #[must_use]
    pub const fn columns(self) -> &'static [&'static str] {
        match self {
            Self::Scopes => SCOPES,
            Self::Sessions => SESSIONS,
            Self::Turns => TURNS,
            Self::Events => EVENTS,
        }
    }

    const fn texts(self) -> &'static [&'static str] {
        match self {
            Self::Turns => &["prompt", "response"],
            Self::Events => &["text"],
            Self::Scopes | Self::Sessions => &[],
        }
    }

    const fn payloads(self) -> &'static [&'static str] {
        match self {
            Self::Events => &["payload"],
            Self::Scopes | Self::Sessions | Self::Turns => &[],
        }
    }

    fn named(name: &str) -> Option<Self> {
        match name {
            "nanocode_log_scopes" => Some(Self::Scopes),
            "nanocode_log_sessions" => Some(Self::Sessions),
            "nanocode_log_turns" => Some(Self::Turns),
            "nanocode_log_events" => Some(Self::Events),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scan {
    pub table: LogTable,
    pub text: bool,
    pub payload: bool,
    pub scope: Option<String>,
    pub kind: Option<String>,
    pub tool: Option<String>,
    pub seq_after: Option<u64>,
    pub seq_max: Option<u64>,
    pub needle: Option<String>,
}

impl Scan {
    #[must_use]
    pub const fn for_table(table: LogTable, text: bool, payload: bool) -> Self {
        Self {
            table,
            text,
            payload,
            scope: None,
            kind: None,
            tool: None,
            seq_after: None,
            seq_max: None,
            needle: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    Whole,
    Leading,
    Newest(usize),
}

pub trait RowSink: MaybeSend {
    fn row(&mut self, cells: &[Option<&str>]) -> bool;

    fn reach(&self) -> Reach {
        Reach::Whole
    }

    fn matched(&self) -> usize {
        0
    }
}

pub trait LogSource: MaybeSend + MaybeSync {
    fn scan<'a>(
        &'a self,
        setup: &'a SessionSetup,
        scan: Scan,
        sink: &'a mut dyn RowSink,
    ) -> StoreFuture<'a, Result<(), LogQueryError>>;

    fn count_hint<'a>(
        &'a self,
        _setup: &'a SessionSetup,
        _scan: &'a Scan,
    ) -> StoreFuture<'a, Result<Option<usize>, LogQueryError>> {
        Box::pin(async { Ok(None) })
    }
}

pub struct Visibility<'a> {
    tenant: Option<&'a str>,
    kinds: Vec<&'a str>,
}

impl<'a> Visibility<'a> {
    #[must_use]
    pub fn of(setup: &'a SessionSetup) -> Self {
        let get = |key: &str| {
            setup
                .settings
                .iter()
                .rev()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.as_str())
        };
        Self {
            tenant: get("nanocode.tenant"),
            kinds: get("nanocode.exclude_kinds")
                .map(|raw| raw.split(',').filter(|kind| !kind.is_empty()).collect())
                .unwrap_or_default(),
        }
    }

    #[must_use]
    pub fn allows(&self, tenant: &str, kind: &str, excluded: bool) -> bool {
        !excluded
            && self
                .tenant
                .is_none_or(|wanted| wanted.is_empty() || tenant == wanted)
            && !self.kinds.contains(&kind)
    }
}

#[must_use]
pub const fn contains_ignore_ascii_case(haystack: &str, needle_lower: &str) -> bool {
    find_ignore_ascii_case_from(haystack.as_bytes(), needle_lower.as_bytes(), 0).is_some()
}

const fn find_ignore_ascii_case_from(h: &[u8], n: &[u8], mut i: usize) -> Option<usize> {
    if n.is_empty() {
        return Some(i);
    }
    if n.len() > h.len() || i > h.len() - n.len() {
        return None;
    }
    let (first, first_upper, end) = (n[0], n[0].to_ascii_uppercase(), h.len() - n.len());
    while i <= end {
        if h[i] == first || h[i] == first_upper {
            let mut j = 1;
            while j < n.len() && h[i + j].to_ascii_lowercase() == n[j] {
                j += 1;
            }
            if j == n.len() {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

const fn count_ignore_ascii_case(haystack: &str, needle_lower: &str, max: usize) -> usize {
    let (h, n) = (haystack.as_bytes(), needle_lower.as_bytes());
    if n.is_empty() || max == 0 {
        return 0;
    }
    let (mut count, mut start) = (0, 0);
    while count < max {
        let Some(pos) = find_ignore_ascii_case_from(h, n, start) else {
            break;
        };
        count += 1;
        start = pos + n.len();
    }
    count
}

fn set_eq_filter(slot: &mut Option<String>, value: &str, impossible: &mut bool) {
    if let Some(existing) = slot {
        *impossible |= existing != value;
    } else {
        *slot = Some(value.to_owned());
    }
}

fn pushdown_scan(
    table: LogTable,
    text: bool,
    payload: bool,
    predicates: &[Predicate],
) -> (Scan, bool, bool) {
    let mut scan = Scan::for_table(table, text, payload);
    let mut count_covered = matches!(table, LogTable::Turns | LogTable::Events);
    let mut impossible = false;
    let raise = |slot: &mut Option<u64>, v: u64| *slot = Some(slot.map_or(v, |p| p.max(v)));
    let lower = |slot: &mut Option<u64>, v: u64| *slot = Some(slot.map_or(v, |p| p.min(v)));
    for pred in predicates {
        let col = pred.column.to_ascii_lowercase();
        match (table, col.as_str(), pred.op) {
            (_, "scope", PredicateOp::Eq) => {
                set_eq_filter(&mut scan.scope, &pred.value, &mut impossible);
            }
            (LogTable::Events, "kind", PredicateOp::Eq) => {
                set_eq_filter(&mut scan.kind, &pred.value, &mut impossible);
            }
            (LogTable::Events, "tool", PredicateOp::Eq) => {
                count_covered = false;
                set_eq_filter(&mut scan.tool, &pred.value, &mut impossible);
                if !pred.value.is_empty() {
                    set_eq_filter(&mut scan.kind, "tool_call", &mut impossible);
                }
            }
            (LogTable::Events | LogTable::Turns, "seq", op) => {
                count_covered = false;
                if let Ok(val) = pred.value.parse::<i64>() {
                    match op {
                        PredicateOp::Gt if val >= 0 => raise(&mut scan.seq_after, val as u64),
                        PredicateOp::Ge if val > 0 => raise(&mut scan.seq_after, (val as u64) - 1),
                        PredicateOp::Eq if val > 0 => {
                            let v = val as u64;
                            raise(&mut scan.seq_after, v - 1);
                            lower(&mut scan.seq_max, v);
                        }
                        PredicateOp::Lt if val <= 0 => impossible = true,
                        PredicateOp::Lt => lower(&mut scan.seq_max, (val as u64) - 1),
                        PredicateOp::Le if val < 0 => impossible = true,
                        PredicateOp::Le => lower(&mut scan.seq_max, val as u64),
                        _ => {}
                    }
                }
            }
            (LogTable::Events, "text", PredicateOp::Like) if scan.needle.is_none() => {
                count_covered = false;
                let inner = pred.value.trim_matches('%');
                if !inner.is_empty() && !inner.contains(['%', '_']) {
                    scan.needle = Some(inner.to_ascii_lowercase());
                }
            }
            _ => count_covered = false,
        }
    }
    if let (Some(after), Some(max)) = (scan.seq_after, scan.seq_max)
        && after >= max
    {
        impossible = true;
    }
    (scan, count_covered, impossible)
}

fn count_result(count: usize) -> QueryResult {
    QueryResult {
        columns: vec!["count".to_owned()],
        rows: vec![vec![Some(count.to_string())]],
        truncated: false,
    }
}

pub async fn select(
    source: &dyn LogSource,
    setup: &SessionSetup,
    bounds: QueryBounds,
    sql: &str,
    params: &[&str],
) -> Result<QueryResult, LogQueryError> {
    setup.validate()?;
    bounds.validate()?;
    validate_readonly_sql(sql)?;
    let parsed = parse_simple_select(sql)?;
    let predicates = match &parsed.where_clause {
        Some(clause) => parse_predicates(clause, params)?,
        None => Vec::new(),
    };
    if let Some((name, args)) = parse_table_function(&parsed.table, params)? {
        let (columns, rows) = function(source, setup, &name, &args).await?;
        let mut selecting = Selecting::new(columns, &parsed, &predicates, bounds)?;
        for row in &rows {
            let cells: Vec<Option<&str>> = row.iter().map(Option::as_deref).collect();
            if !selecting.row(&cells) {
                break;
            }
        }
        return Ok(selecting.finish());
    }
    let table = LogTable::named(&parsed.table).ok_or_else(|| {
        LogQueryError::Rejected(format!("unknown table in memory engine: {}", parsed.table))
    })?;
    let (scan, count_covered, impossible) = pushdown_scan(
        table,
        parsed.mentions(table.texts(), &predicates),
        parsed.mentions(table.payloads(), &predicates),
        &predicates,
    );
    let mut selecting = Selecting::new(table.columns(), &parsed, &predicates, bounds)?;
    if impossible {
        return Ok(selecting.finish());
    }
    if parsed.count_only
        && count_covered
        && let Some(count) = source.count_hint(setup, &scan).await?
    {
        return Ok(count_result(count));
    }
    source.scan(setup, scan, &mut selecting).await?;
    Ok(selecting.finish())
}

type Owned = Vec<Option<String>>;

fn row_bytes(row: &[Option<String>]) -> usize {
    row.iter()
        .map(|cell| cell.as_ref().map_or(4, String::len))
        .sum()
}

struct Selecting {
    predicates: Vec<(Option<usize>, PredicateOp, String)>,
    names: Vec<String>,
    indices: Vec<usize>,
    order: Option<(usize, bool)>,
    reach: Reach,
    count_only: bool,
    cap: usize,
    max_bytes: usize,
    matched: usize,
    bytes: usize,
    full: bool,
    rows: Vec<(Option<String>, usize, Owned)>,
}

impl Selecting {
    fn new(
        columns: &[&str],
        parsed: &ParsedSelect,
        predicates: &[Predicate],
        bounds: QueryBounds,
    ) -> Result<Self, LogQueryError> {
        let pos = |name: &str| {
            columns
                .iter()
                .position(|col| col.eq_ignore_ascii_case(name))
        };
        let (names, indices) = if parsed.count_only {
            (Vec::new(), Vec::new())
        } else {
            select_projection(columns, &parsed.columns)?
        };
        let max_rows = usize::try_from(bounds.max_rows).unwrap_or(usize::MAX);
        let cap = parsed.limit.map_or(max_rows, |limit| limit.min(max_rows));
        let order = parsed
            .order_by
            .as_ref()
            .and_then(|(col, desc)| Some((pos(col)?, *desc)));
        let newest = parsed
            .order_by
            .as_ref()
            .is_some_and(|(col, desc)| *desc && col.eq_ignore_ascii_case("seq"))
            && pos("seq").is_some();
        let reach = match order {
            _ if parsed.count_only => Reach::Whole,
            None => Reach::Leading,
            Some(_) if newest => Reach::Newest(cap),
            Some(_) => Reach::Whole,
        };
        let predicates = predicates
            .iter()
            .map(|p| {
                let v = if matches!(p.op, PredicateOp::Like) {
                    p.value.to_ascii_lowercase()
                } else {
                    p.value.clone()
                };
                (pos(&p.column), p.op, v)
            })
            .collect();
        Ok(Self {
            predicates,
            names,
            indices,
            order,
            reach,
            count_only: parsed.count_only,
            cap,
            max_bytes: usize::try_from(bounds.max_bytes).unwrap_or(usize::MAX),
            matched: 0,
            bytes: 0,
            full: false,
            rows: Vec::new(),
        })
    }

    fn trim(&mut self) {
        if let Some((_, desc)) = self.order {
            let unordered = crate::sim::mutated(crate::sim::Mutation::TiesUnordered);
            self.rows.sort_by(|l, r| {
                let ord = compare_values(
                    l.0.as_deref().unwrap_or_default(),
                    r.0.as_deref().unwrap_or_default(),
                )
                .then(if unordered {
                    Ordering::Equal
                } else {
                    l.1.cmp(&r.1)
                });
                if desc { ord.reverse() } else { ord }
            });
        }
        self.rows.truncate(self.cap);
    }

    fn finish(mut self) -> QueryResult {
        if self.count_only {
            return count_result(self.matched);
        }
        self.trim();
        let mut truncated = self.full || self.matched > self.rows.len();
        let mut rows = Vec::with_capacity(self.rows.len());
        let mut total = 0usize;
        for (_, _, row) in self.rows {
            let bytes = row_bytes(&row);
            if !rows.is_empty() && total.saturating_add(bytes) > self.max_bytes {
                truncated = true;
                break;
            }
            total = total.saturating_add(bytes);
            rows.push(row);
        }
        QueryResult {
            columns: self.names,
            rows,
            truncated,
        }
    }
}

impl RowSink for Selecting {
    fn reach(&self) -> Reach {
        self.reach
    }

    fn matched(&self) -> usize {
        self.matched
    }

    fn row(&mut self, cells: &[Option<&str>]) -> bool {
        if !self
            .predicates
            .iter()
            .all(|(idx, op, val)| idx.is_some_and(|i| matches_value(*op, cell(cells, i), val)))
        {
            return true;
        }
        self.matched += 1;
        if self.count_only {
            return true;
        }
        if self.order.is_none() && self.rows.len() >= self.cap {
            return false;
        }
        if self.order.is_some() && self.cap == 0 {
            return true;
        }
        let projected: Owned = self.indices.iter().map(|&idx| owned(cells, idx)).collect();
        if let Some((index, _)) = self.order {
            self.rows
                .push((owned(cells, index), self.matched, projected));
            if self.rows.len() > self.cap.saturating_mul(2) {
                self.trim();
            }
        } else {
            let bytes = row_bytes(&projected);
            if !self.rows.is_empty() && self.bytes.saturating_add(bytes) > self.max_bytes {
                self.full = true;
                return false;
            }
            self.bytes = self.bytes.saturating_add(bytes);
            self.rows.push((None, self.matched, projected));
        }
        true
    }
}

const SEARCH_EVENTS: &[&str] = &[
    "scope", "turn_id", "seq", "kind", "tool", "snippet", "at_ms", "rank",
];
const SEARCH_TURNS: &[&str] = &[
    "scope",
    "turn_id",
    "seq",
    "status",
    "outcome",
    "actor",
    "prompt",
    "snippet",
    "started_at_ms",
    "rank",
];
const GREP_EVENTS: &[&str] = &[
    "scope", "turn_id", "seq", "kind", "tool", "snippet", "at_ms",
];

struct Ranked<F> {
    cap: usize,
    rank: F,
    kept: Vec<(f32, i64, Owned)>,
}

impl<F> Ranked<F> {
    fn trim(&mut self) {
        self.kept
            .sort_by(|l, r| r.0.total_cmp(&l.0).then_with(|| r.1.cmp(&l.1)));
        self.kept.truncate(self.cap);
    }
}

impl<F: FnMut(&[Option<&str>]) -> Option<(f32, i64, Owned)> + MaybeSend> RowSink for Ranked<F> {
    fn row(&mut self, cells: &[Option<&str>]) -> bool {
        if let Some(entry) = (self.rank)(cells) {
            self.kept.push(entry);
            if self.kept.len() > self.cap.saturating_mul(2) {
                self.trim();
            }
        }
        true
    }
}

fn cell<'c>(cells: &[Option<&'c str>], index: usize) -> &'c str {
    cells.get(index).copied().flatten().unwrap_or_default()
}

fn owned(cells: &[Option<&str>], index: usize) -> Option<String> {
    cells.get(index).copied().flatten().map(str::to_owned)
}

fn function_cap(args: &[String], at: usize) -> usize {
    args.get(at)
        .and_then(|val| val.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 500)
}

async fn run_ranked<F>(
    source: &dyn LogSource,
    setup: &SessionSetup,
    scan: Scan,
    cap: usize,
    rank: F,
) -> Result<Vec<Owned>, LogQueryError>
where
    F: FnMut(&[Option<&str>]) -> Option<(f32, i64, Owned)> + MaybeSend,
{
    let mut ranked = Ranked {
        cap,
        kept: Vec::new(),
        rank,
    };
    source.scan(setup, scan, &mut ranked).await?;
    ranked.trim();
    Ok(ranked.kept.into_iter().map(|entry| entry.2).collect())
}

fn event_scan(scope: &str, tool: &str, needle: Option<String>) -> Scan {
    let mut scan = Scan::for_table(LogTable::Events, true, false);
    if !scope.is_empty() {
        scan.scope = Some(scope.to_owned());
    }
    if !tool.is_empty() {
        scan.tool = Some(tool.to_owned());
        scan.kind = Some("tool_call".to_owned());
    }
    scan.needle = needle;
    scan
}

fn event_hit_row(cells: &[Option<&str>], snippet: String, rank: Option<f32>) -> Owned {
    let mut row: Owned = [0, 4, 1, 5, 6]
        .into_iter()
        .map(|i| owned(cells, i))
        .collect();
    row.push(Some(snippet));
    row.push(owned(cells, 11));
    if let Some(score) = rank {
        row.push(Some(format!("{score:.3}")));
    }
    row
}

async fn function(
    source: &dyn LogSource,
    setup: &SessionSetup,
    name: &str,
    args: &[String],
) -> Result<(&'static [&'static str], Vec<Owned>), LogQueryError> {
    let arg = |at: usize| args.get(at).map_or("", String::as_str);
    match name.to_ascii_lowercase().as_str() {
        "nanocode_log_search_events" => {
            let parsed = parse_websearch_query(arg(0));
            let (scope_f, tool_f) = (arg(1), arg(2));
            let scan = event_scan(scope_f, tool_f, None);
            let rows = run_ranked(source, setup, scan, function_cap(args, 3), |cells| {
                let (scope, kind, tool, text) = (
                    cell(cells, 0),
                    cell(cells, 5),
                    cell(cells, 6),
                    cell(cells, 9),
                );
                if (!scope_f.is_empty() && scope != scope_f)
                    || (!tool_f.is_empty() && tool != tool_f)
                {
                    return None;
                }
                let score = score_weighted_parts(&parsed, &[tool, kind], &[text], &[]);
                (score > 0.0).then(|| {
                    (
                        score,
                        cell(cells, 11).parse::<i64>().unwrap_or(0),
                        event_hit_row(cells, make_snippet(text, &parsed.highlights), Some(score)),
                    )
                })
            })
            .await?;
            Ok((SEARCH_EVENTS, rows))
        }
        "nanocode_log_search_turns" => {
            let parsed = parse_websearch_query(arg(0));
            let scope_f = arg(1);
            let mut scan = Scan::for_table(LogTable::Turns, true, false);
            if !scope_f.is_empty() {
                scan.scope = Some(scope_f.to_owned());
            }
            let rows = run_ranked(source, setup, scan, function_cap(args, 2), |cells| {
                if !scope_f.is_empty() && cell(cells, 0) != scope_f {
                    return None;
                }
                let (status, outcome, actor) = (cell(cells, 4), cell(cells, 5), cell(cells, 6));
                let (prompt, response) = (cell(cells, 7), cell(cells, 8));
                let score = score_weighted_parts(
                    &parsed,
                    &[prompt],
                    &[response],
                    &[actor, status, outcome],
                );
                (score > 0.0).then(|| {
                    let body = if response.is_empty() {
                        prompt
                    } else {
                        response
                    };
                    let mut row: Owned = [0, 1, 3, 4, 5, 6, 7]
                        .into_iter()
                        .map(|idx| owned(cells, idx))
                        .collect();
                    row.push(Some(make_snippet(body, &parsed.highlights)));
                    row.push(owned(cells, 9));
                    row.push(Some(format!("{score:.3}")));
                    (score, cell(cells, 9).parse::<i64>().unwrap_or(0), row)
                })
            })
            .await?;
            Ok((SEARCH_TURNS, rows))
        }
        "nanocode_log_grep_events" => {
            let needle = arg(0).to_ascii_lowercase();
            if needle.is_empty() {
                return Ok((GREP_EVENTS, Vec::new()));
            }
            let needles = [needle.clone()];
            let (scope_f, tool_f) = (arg(1), arg(2));
            let scan = event_scan(scope_f, tool_f, Some(needle.clone()));
            let rows = run_ranked(source, setup, scan, function_cap(args, 3), |cells| {
                let (scope, tool, text) = (cell(cells, 0), cell(cells, 6), cell(cells, 9));
                if (!scope_f.is_empty() && scope != scope_f)
                    || (!tool_f.is_empty() && tool != tool_f)
                    || !contains_ignore_ascii_case(text, needle.as_str())
                {
                    return None;
                }
                Some((
                    0.0,
                    cell(cells, 11).parse::<i64>().unwrap_or(0),
                    event_hit_row(cells, make_snippet(text, &needles), None),
                ))
            })
            .await?;
            Ok((GREP_EVENTS, rows))
        }
        _ => Err(LogQueryError::Rejected(format!(
            "unsupported table function in memory engine: {name}"
        ))),
    }
}

impl ParsedSelect {
    fn mentions(&self, cols: &[&str], predicates: &[Predicate]) -> bool {
        if cols.is_empty() {
            return false;
        }
        let named = |name: &str| cols.iter().any(|col| col.eq_ignore_ascii_case(name));
        let projected = !self.count_only
            && self.columns.iter().any(|item| {
                let base = item.split_whitespace().next().unwrap_or_default();
                base == "*" || named(base)
            });
        projected
            || predicates.iter().any(|pred| named(&pred.column))
            || self.order_by.as_ref().is_some_and(|(col, _)| named(col))
    }
}

fn matches_value(op: PredicateOp, cell: &str, value: &str) -> bool {
    match op {
        PredicateOp::Eq => cell == value,
        PredicateOp::Ne => cell != value,
        PredicateOp::Gt => compare_values(cell, value).is_gt(),
        PredicateOp::Ge => compare_values(cell, value).is_ge(),
        PredicateOp::Lt => compare_values(cell, value).is_lt(),
        PredicateOp::Le => compare_values(cell, value).is_le(),
        PredicateOp::Like => like_match_ignore_ascii_case(cell, value),
    }
}

#[derive(Default)]
pub(crate) struct ParsedQuery {
    phrases: Vec<String>,
    groups: Vec<Vec<String>>,
    excludes: Vec<String>,
    highlights: Vec<String>,
    has_space_term: bool,
}

impl ParsedQuery {
    fn push(&mut self, piece: String, negated: bool, is_phrase: bool, pending_or: &mut bool) {
        if piece.is_empty() {
            *pending_or = false;
            return;
        }
        self.has_space_term |= piece.contains(' ');
        if negated {
            self.excludes.push(piece);
            *pending_or = false;
            return;
        }
        self.highlights.push(piece.clone());
        if *pending_or && let Some(last) = self.groups.last_mut() {
            last.push(piece);
        } else if is_phrase {
            self.phrases.push(piece);
        } else {
            self.groups.push(vec![piece]);
        }
        *pending_or = false;
    }
}

pub(crate) fn parse_websearch_query(query: &str) -> ParsedQuery {
    let mut parsed = ParsedQuery::default();
    let mut chars = query.chars().peekable();
    let mut pending_or = false;
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            let _ = chars.next();
            continue;
        }
        let negated = ch == '-';
        if negated {
            let _ = chars.next();
            if chars.peek().is_none_or(|next| next.is_whitespace()) {
                continue;
            }
        }
        if chars.peek() == Some(&'"') {
            let _ = chars.next();
            let phrase: String = chars.by_ref().take_while(|&c| c != '"').collect();
            parsed.push(
                phrase.trim().to_ascii_lowercase(),
                negated,
                true,
                &mut pending_or,
            );
            continue;
        }
        let mut token = String::new();
        while let Some(&next) = chars.peek() {
            if next.is_whitespace() || next == '"' {
                break;
            }
            token.push(next);
            let _ = chars.next();
        }
        let token = token.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
        if !negated && token == "OR" && !parsed.groups.is_empty() {
            pending_or = true;
            continue;
        }
        parsed.push(token.to_ascii_lowercase(), negated, false, &mut pending_or);
    }
    parsed
}

fn parts_count(parts: &[&str], needle_lower: &str, joined_needed: bool, cap: usize) -> usize {
    if parts.len() == 1 {
        return count_ignore_ascii_case(parts[0], needle_lower, cap);
    }
    if !joined_needed {
        let mut total = 0;
        for part in parts {
            total += count_ignore_ascii_case(part, needle_lower, cap - total);
            if total >= cap {
                return cap;
            }
        }
        return total;
    }
    count_ignore_ascii_case(&parts.join(" "), needle_lower, cap)
}

pub(crate) fn score_weighted_parts(
    parsed: &ParsedQuery,
    primary: &[&str],
    secondary: &[&str],
    tertiary: &[&str],
) -> f32 {
    if parsed.phrases.is_empty() && parsed.groups.is_empty() {
        return 0.0;
    }
    let join = parsed.has_space_term;
    let tiers = [
        (primary, 2.0f32, 0.25f32),
        (secondary, 1.0, 0.25),
        (tertiary, 0.5, 0.1),
    ];
    if parsed.excludes.iter().any(|b| {
        tiers
            .iter()
            .any(|(parts, _, _)| parts_count(parts, b, join, 1) > 0)
    }) {
        return 0.0;
    }
    let weight = |term: &str| {
        tiers.iter().fold(0.0f32, |acc, (parts, base, step)| {
            let count = parts_count(parts, term, join, 4);
            if count > 0 {
                acc + base + step * (count - 1) as f32
            } else {
                acc
            }
        })
    };
    let mut total = 0.0f32;
    for phrase in &parsed.phrases {
        let hit = weight(phrase);
        if hit <= 0.0 {
            return 0.0;
        }
        total += hit;
    }
    for group in &parsed.groups {
        let best = group.iter().fold(0.0f32, |acc, term| acc.max(weight(term)));
        if best <= 0.0 {
            return 0.0;
        }
        total += best;
    }
    total
}

fn make_snippet(text: &str, needles: &[String]) -> String {
    const WINDOW_CHARS: usize = 240;
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    if chars.len() <= WINDOW_CHARS {
        return text.to_owned();
    }
    let anchor_char = needles
        .iter()
        .filter(|n| !n.is_empty())
        .filter_map(|n| find_ignore_ascii_case_from(text.as_bytes(), n.as_bytes(), 0))
        .min()
        .map_or(0, |byte| chars.partition_point(|&(idx, _)| idx < byte));
    let start_char = anchor_char.saturating_sub(60);
    let end_char = (start_char + WINDOW_CHARS).min(chars.len());
    let start_byte = chars.get(start_char).map_or(0, |&(idx, _)| idx);
    let end_byte = chars.get(end_char).map_or(text.len(), |&(idx, _)| idx);
    let slice = text.get(start_byte..end_byte).unwrap_or(text);
    format!(
        "{}{slice}{}",
        if start_char > 0 { "..." } else { "" },
        if end_char < chars.len() { "..." } else { "" },
    )
}

struct ParsedSelect {
    columns: Vec<String>,
    table: String,
    where_clause: Option<String>,
    order_by: Option<(String, bool)>,
    limit: Option<usize>,
    count_only: bool,
}

fn parse_param_index(raw: &str) -> Option<usize> {
    raw.strip_prefix('$')
        .or_else(|| raw.strip_prefix('?'))
        .and_then(|rest| rest.parse::<usize>().ok())
        .filter(|&index| index >= 1)
}

fn parse_table_function(
    source: &str,
    params: &[&str],
) -> Result<Option<(String, Vec<String>)>, LogQueryError> {
    let Some(open) = source.find('(') else {
        return Ok(None);
    };
    let close = source
        .rfind(')')
        .ok_or_else(|| LogQueryError::Rejected("unclosed table function call".to_owned()))?;
    let name = source[..open].trim().to_owned();
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut chars = source[open + 1..close].chars().peekable();
    while let Some(ch) = chars.next() {
        match (in_single, ch) {
            (true, '\'') if chars.peek() == Some(&'\'') => {
                let _ = chars.next();
                current.push('\'');
            }
            (true, '\'') => in_single = false,
            (false, '\'') => in_single = true,
            (false, ',') => {
                args.push(resolve_fn_arg(&current, params)?);
                current.clear();
            }
            (_, ch) => current.push(ch),
        }
    }
    if !current.trim().is_empty() || !args.is_empty() {
        args.push(resolve_fn_arg(&current, params)?);
    }
    Ok(Some((name, args)))
}

fn resolve_fn_arg(raw: &str, params: &[&str]) -> Result<String, LogQueryError> {
    let trimmed = raw.trim();
    let base = trimmed.split("::").next().unwrap_or(trimmed).trim();
    if let Some(index) = parse_param_index(base) {
        return params
            .get(index - 1)
            .map(|value| (*value).to_owned())
            .ok_or_else(|| LogQueryError::Rejected(format!("missing parameter {base}")));
    }
    Ok(base.to_owned())
}

fn parse_simple_select(sql: &str) -> Result<ParsedSelect, LogQueryError> {
    let cleaned = sql.trim().trim_end_matches(';').trim();
    let upper = cleaned.to_ascii_uppercase();
    let Some(after_select) = upper.strip_prefix("SELECT") else {
        return Err(LogQueryError::Rejected(
            "memory engine supports SELECT statements only".to_owned(),
        ));
    };
    let from_pos = find_keyword(after_select, "FROM")
        .ok_or_else(|| LogQueryError::Rejected("SELECT statement missing FROM".to_owned()))?;
    let cols_raw = cleaned[6..6 + from_pos].trim();
    let rest = cleaned[10 + from_pos..].trim();
    let rest_upper = rest.to_ascii_uppercase();

    let where_pos = find_keyword(&rest_upper, "WHERE");
    let order_pos = find_keyword(&rest_upper, "ORDER BY");
    let limit_pos = find_keyword(&rest_upper, "LIMIT");

    let slice = |start: usize, ends: &[Option<usize>]| {
        let end = ends
            .iter()
            .flatten()
            .copied()
            .filter(|&o| o >= start)
            .min()
            .unwrap_or(rest.len());
        rest.get(start..end).unwrap_or_default().trim()
    };

    let table_raw = slice(0, &[where_pos, order_pos, limit_pos]);
    let table = if table_raw.contains('(') {
        table_raw.to_owned()
    } else {
        table_raw
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
    };
    let where_clause = where_pos.map(|p| slice(p + 5, &[order_pos, limit_pos]).to_owned());
    let order_by = order_pos.and_then(|p| {
        let mut parts = slice(p + 8, &[limit_pos]).split_whitespace();
        let col = parts.next()?.trim_end_matches(',').to_owned();
        let desc = parts.next().is_some_and(|d| d.eq_ignore_ascii_case("DESC"));
        Some((col, desc))
    });
    let limit = limit_pos
        .and_then(|p| rest.get(p + 5..))
        .and_then(|tail| tail.split_whitespace().next())
        .and_then(|num| num.parse::<usize>().ok());
    let count_only = cols_raw.eq_ignore_ascii_case("COUNT(*)")
        || cols_raw.to_ascii_uppercase().starts_with("COUNT(*) ");
    let columns = cols_raw
        .split(',')
        .map(|part| part.trim().to_owned())
        .filter(|part| !part.is_empty())
        .collect();

    Ok(ParsedSelect {
        columns,
        table,
        where_clause,
        order_by,
        limit,
        count_only,
    })
}

const fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn find_keyword(upper: &str, keyword: &str) -> Option<usize> {
    let (bytes, target) = (upper.as_bytes(), keyword.as_bytes());
    let (mut index, mut in_single, mut depth) = (0usize, false, 0usize);
    while index + target.len() <= bytes.len() {
        match bytes[index] {
            b'\'' => in_single = !in_single,
            b'(' if !in_single => depth = depth.saturating_add(1),
            b')' if !in_single => depth = depth.saturating_sub(1),
            _ if !in_single && depth == 0 && &bytes[index..index + target.len()] == target => {
                let before = index == 0 || !is_ident_byte(bytes[index - 1]);
                let after = index + target.len() == bytes.len()
                    || !is_ident_byte(bytes[index + target.len()]);
                if before && after {
                    return Some(index);
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

#[derive(Clone, Copy)]
enum PredicateOp {
    Eq,
    Ne,
    Ge,
    Le,
    Gt,
    Lt,
    Like,
}

struct Predicate {
    column: String,
    op: PredicateOp,
    value: String,
}

fn parse_predicates(clause: &str, params: &[&str]) -> Result<Vec<Predicate>, LogQueryError> {
    let upper = clause.to_ascii_uppercase();
    let mut predicates = Vec::new();
    let mut start = 0usize;
    loop {
        let end = upper
            .get(start..)
            .and_then(|tail| find_keyword(tail, "AND"))
            .map_or(clause.len(), |offset| start + offset);
        let trimmed = clause.get(start..end).unwrap_or_default().trim();
        if !trimmed.is_empty() {
            let (col, op, rhs) = split_predicate(trimmed)?;
            predicates.push(Predicate {
                column: col.to_owned(),
                op,
                value: resolve_value(rhs, params),
            });
        }
        if end >= clause.len() {
            break;
        }
        start = end + 3;
    }
    Ok(predicates)
}

fn split_predicate(expr: &str) -> Result<(&str, PredicateOp, &str), LogQueryError> {
    let upper = expr.to_ascii_uppercase();
    for kw in ["ILIKE", "LIKE"] {
        if let Some(pos) = find_keyword(&upper, kw) {
            return Ok((
                expr[..pos].trim(),
                PredicateOp::Like,
                expr[pos + kw.len()..].trim(),
            ));
        }
    }
    for (symbol, op) in [
        (">=", PredicateOp::Ge),
        ("<=", PredicateOp::Le),
        ("<>", PredicateOp::Ne),
        ("!=", PredicateOp::Ne),
        ("=", PredicateOp::Eq),
        (">", PredicateOp::Gt),
        ("<", PredicateOp::Lt),
    ] {
        if let Some((col, rhs)) = expr.split_once(symbol) {
            return Ok((col.trim(), op, rhs.trim()));
        }
    }
    Err(LogQueryError::Rejected(format!(
        "unsupported WHERE predicate in memory engine: {expr}"
    )))
}

fn resolve_value(rhs: &str, params: &[&str]) -> String {
    if let Some(stripped) = rhs.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')) {
        return stripped.replace("''", "'");
    }
    parse_param_index(rhs)
        .and_then(|index| params.get(index - 1).copied())
        .unwrap_or(rhs)
        .to_owned()
}

fn compare_values(left: &str, right: &str) -> Ordering {
    if let (Ok(l), Ok(r)) = (left.parse::<i64>(), right.parse::<i64>()) {
        return l.cmp(&r);
    }
    if let (Ok(l), Ok(r)) = (left.parse::<f64>(), right.parse::<f64>()) {
        return l.total_cmp(&r);
    }
    left.cmp(right)
}

fn like_match_ignore_ascii_case(text: &str, pattern_lower: &str) -> bool {
    let inner = pattern_lower.trim_matches('%');
    match (pattern_lower.starts_with('%'), pattern_lower.ends_with('%')) {
        (true, true) => contains_ignore_ascii_case(text, inner),
        (true, false) => text
            .len()
            .checked_sub(inner.len())
            .and_then(|start| text.get(start..))
            .is_some_and(|tail| tail.eq_ignore_ascii_case(inner)),
        (false, true) => text
            .get(..inner.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(inner)),
        (false, false) => text.eq_ignore_ascii_case(pattern_lower),
    }
}

fn select_projection(
    all_columns: &[&str],
    requested: &[String],
) -> Result<(Vec<String>, Vec<usize>), LogQueryError> {
    if requested.len() == 1 && requested[0] == "*" {
        return Ok((
            all_columns.iter().map(|&col| col.to_owned()).collect(),
            (0..all_columns.len()).collect(),
        ));
    }
    let (mut names, mut indices) = (
        Vec::with_capacity(requested.len()),
        Vec::with_capacity(requested.len()),
    );
    for item in requested {
        let base = item.split_whitespace().next().unwrap_or_default();
        let idx = all_columns
            .iter()
            .position(|col| col.eq_ignore_ascii_case(base))
            .ok_or_else(|| LogQueryError::Rejected(format!("unknown column: {base}")))?;
        names.push(base.to_owned());
        indices.push(idx);
    }
    Ok((names, indices))
}
