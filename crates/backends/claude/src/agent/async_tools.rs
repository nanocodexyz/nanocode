use super::*;
use ContentBlock::{ToolResult, ToolUse};
use ToolResultStatus as S;
use nanocode_backend_claude_client::{ASYNC_WAIT_TOOL_NAME, ToolResultStatus};
use nanocode_code_mode::code_mode_spec::{RUNNING_STATUS, unchanged_yield};
use nanocode_platform::{elapsed, now, spawn, timeout};
use std::collections::BTreeMap;
use std::result::Result as StdResult;

pub(super) type Jobs = Arc<Atom<Board>>;
#[derive(Clone, Default)]
pub(super) struct Board {
    jobs: BTreeMap<String, (u64, Work)>,
    next: u64,
    scanned: bool,
}
#[derive(Clone)]
enum Work {
    Cell(u64),
    Host(Arc<Live>),
    Lost,
}
#[derive(Default)]
struct Live {
    done: nanocode_sync::Notify,
    reply: Slot<StdResult<ClaudeToolReply, String>>,
}
pub(super) enum Held {
    Late(ContentBlock),
    Quiet,
}

const DETACHED: &str = "This tool call is still running. Its result arrives later.";
const STOPPED: &str = "This tool call was stopped before it finished. Its outcome is unknown.";
const LATE: &str = "_nanocode_late";
const CALL: &str = "_nanocode_async_call";
const WAITED: &str = "_nanocode_async_waited";
const QUIET: &str = "_nanocode_async_quiet";
const RUNNING: &str = "_nanocode_async_running";
const HOLD_SLICE_SECONDS: u64 = 30;

fn reply(text: impl Into<String>, is_error: bool, flag: Option<&str>) -> ClaudeToolReply {
    ClaudeToolReply {
        content: ToolResultContent::Text(text.into()),
        is_error,
        metadata: flag.map(|k| json!({ k: true })),
        structured_result: None,
    }
}
pub(super) fn is_wait(state: &State, name: &str) -> bool {
    state.async_cells.is_some() && name == ASYNC_WAIT_TOOL_NAME
}
pub(crate) fn detached(metadata: Option<&Value>) -> bool {
    metadata.is_some_and(|m| m.get(RUNNING).is_some())
}
pub(super) fn hosted(name: &str) -> bool {
    !matches!(name, "exec" | "wait") && name != ASYNC_WAIT_TOOL_NAME
}
pub(super) fn unanswered(id: String) -> ContentBlock {
    ContentBlock::tool_result_with_status(id, ToolResultContent::Text(DETACHED.into()), S::Running)
}
pub(super) fn install(
    definitions: &mut Vec<ToolDefinition>,
    handlers: &mut HashMap<String, Handler>,
    dynamic: &mut Vec<DynamicToolsFactory>,
    hooks: &[Arc<dyn crate::ClaudeToolHooks>],
    code_cells: &mut HashSet<String>,
    after: Option<Duration>,
) -> Option<Jobs> {
    let (inner, jobs) = (Arc::new(Atom::new(None::<Handler>)), Jobs::default());
    let code = handlers.contains_key("exec");
    if code {
        inner.set(Some(handlers.remove("wait")?));
        definitions.retain(|d| d.name != "wait");
    } else if dynamic.is_empty() && after.is_none() {
        return None;
    }
    if let Some(after) = after {
        for (name, h) in handlers.iter_mut() {
            if !matches!(name.as_str(), "exec" | "wait") && !code_cells.contains(name) {
                *h = detach(h.clone(), jobs.clone(), after);
            }
        }
    }
    if !dynamic.is_empty() && (!code || after.is_some()) {
        for f in dynamic.iter_mut() {
            let (orig, inner, hooks, jobs) =
                (f.clone(), inner.clone(), hooks.to_vec(), jobs.clone());
            *f = Arc::new(move || {
                let mut cat = orig();
                if !code
                    && cat.tools.iter().any(|(t, _)| t.name == "exec")
                    && let Some(at) = cat.tools.iter().position(|(t, _)| t.name == "wait")
                {
                    let (_, mut h) = cat.tools.remove(at);
                    for hook in hooks.iter().rev() {
                        h = hooked_handler("wait".into(), h, hook.clone());
                    }
                    inner.set(Some(h));
                }
                if let Some(after) = after {
                    for (t, h) in &mut cat.tools {
                        if !matches!(t.name.as_str(), "exec" | "wait") {
                            *h = detach(h.clone(), jobs.clone(), after);
                        }
                    }
                }
                cat
            });
        }
        if !code {
            code_cells.insert(ASYNC_WAIT_TOOL_NAME.into());
        }
    }
    let j = jobs.clone();
    handlers.insert(
        ASYNC_WAIT_TOOL_NAME.into(),
        Arc::new(move |input, inv| Box::pin(run_wait(inner.get(), j.clone(), input, inv))),
    );
    Some(jobs)
}
fn spawn_host(work: ToolResultFuture, stopped: bool) -> Work {
    let live = Arc::new(Live::default());
    let sink = live.clone();
    spawn(async move {
        let out = work.await;
        sink.reply.put(if stopped {
            out.map_err(|_| STOPPED.into())
        } else {
            out
        });
        sink.done.notify_one();
    });
    Work::Host(live)
}
fn detach(handler: Handler, jobs: Jobs, after: Duration) -> Handler {
    Arc::new(move |input, inv| {
        let (call, jobs, mut work) = (inv.call_id.clone(), jobs.clone(), handler(input, inv));
        Box::pin(async move {
            if let Ok(r) = timeout(after, &mut work).await {
                return r;
            }
            enroll(&jobs, call, spawn_host(work, false));
            Ok(reply(DETACHED, false, Some(RUNNING)))
        })
    })
}
fn enroll(jobs: &Jobs, call: String, work: Work) {
    jobs.update(|b| {
        let order = b.next;
        b.next = order.saturating_add(1);
        b.jobs.insert(call.clone(), (order, work.clone()));
    });
}
fn revive_one(s: &State, j: &Jobs, call: &str, name: &str, ctx: (&AgentEventPublisher, &Cursor)) {
    if j.read(|b| b.jobs.contains_key(call)) {
        return;
    }
    let work = match &s.recovery {
        Some(rec) if hosted(name) => spawn_host(rec(name, s.invocation(call, ctx.0, ctx.1)), true),
        _ => Work::Lost,
    };
    enroll(j, call.to_owned(), work);
}
pub(super) fn crashed(
    state: &State,
    id: &str,
    name: &str,
    events: &AgentEventPublisher,
    cursor: &Cursor,
) -> Option<ContentBlock> {
    let jobs = state.async_cells.as_ref().filter(|_| hosted(name))?;
    revive_one(state, jobs, id, name, (events, cursor));
    Some(unanswered(id.to_owned()))
}
pub(super) fn revive(
    state: &State,
    msgs: &[HistoryMessage],
    events: &AgentEventPublisher,
    cursor: &Cursor,
) {
    let Some(j) = &state.async_cells else { return };
    if j.read(|b| b.scanned) {
        return;
    }
    j.update(|b| b.scanned = true);
    let mut open = Vec::<String>::new();
    for m in msgs
        .iter()
        .filter(|m| m.role() == Role::User && m.mentions("status"))
    {
        for b in &m.view().content {
            if let ToolResult {
                tool_use_id: id, ..
            } = b
            {
                match b.tool_result_status() {
                    Some(S::Running) if !open.contains(id) => open.push(id.clone()),
                    Some(S::Running) | None => {}
                    Some(_) => open.retain(|c| c != id),
                }
            }
        }
    }
    open.retain(|c| j.read(|b| !b.jobs.contains_key(c)));
    if open.is_empty() {
        return;
    }
    let mut names = BTreeMap::<String, String>::new();
    for m in msgs
        .iter()
        .rev()
        .filter(|m| m.role() == Role::Assistant && m.mentions("tool_use"))
    {
        for b in &m.view().content {
            if let ToolUse { id, name, .. } = b
                && open.contains(id)
            {
                names.insert(id.clone(), name.clone());
            }
        }
        if names.len() == open.len() {
            break;
        }
    }
    for call in open {
        revive_one(
            state,
            j,
            &call,
            names.get(&call).map_or("", String::as_str),
            (events, cursor),
        );
    }
}
fn pick(jobs: &Jobs, cell: Option<u64>) -> Option<(String, Work)> {
    jobs.read(|b| {
        let hit = cell.and_then(|w| {
            b.jobs
                .iter()
                .find(|(_, (_, x))| matches!(x, Work::Cell(c) if *c == w))
        });
        let found = hit.or_else(|| b.jobs.iter().min_by_key(|(_, (o, _))| *o))?;
        Some((found.0.clone(), found.1.1.clone()))
    })
}
async fn run_wait(
    inner: Arc<Option<Handler>>,
    jobs: Jobs,
    input: Value,
    inv: ClaudeToolInvocation,
) -> StdResult<ClaudeToolReply, String> {
    let nothing = || Ok(reply("No call is running.", false, None));
    let cell = input.get("cell_id").and_then(|v| match v {
        Value::String(s) => s.parse().ok(),
        other => other.as_u64(),
    });
    let Some((call, work)) = pick(&jobs, cell) else {
        return nothing();
    };
    let secs = input.get("timeout_seconds").and_then(Value::as_u64);
    let began = now();
    let mut out = match work {
        Work::Cell(cell) => {
            let Some(inner) = inner.as_ref().clone() else {
                return nothing();
            };
            let mut args = json!({ "cell_id": cell.to_string() });
            if let Some(s) = secs {
                args["yield_time_ms"] = json!(s.saturating_mul(1000));
            }
            inner(args, inv).await?
        }
        Work::Host(live) => {
            let wait = Duration::from_secs(secs.unwrap_or(HOLD_SLICE_SECONDS));
            let res = timeout(wait, async {
                loop {
                    if let Some(r) = live.reply.take() {
                        return r;
                    }
                    live.done.notified().await;
                }
            })
            .await;
            match res.ok() {
                Some(Ok(r)) => r,
                Some(Err(e)) => reply(e, true, None),
                None => reply("", false, Some(QUIET)),
            }
        }
        Work::Lost => reply(STOPPED, true, None),
    };
    let waited = elapsed(began).as_secs();
    if let Some(f) = out
        .metadata
        .get_or_insert_with(|| json!({}))
        .as_object_mut()
    {
        f.insert(CALL.into(), Value::from(call));
        f.insert(WAITED.into(), Value::from(waited));
    }
    Ok(out)
}
fn leading_text(c: &ToolResultContent) -> Option<&str> {
    match c {
        ToolResultContent::Text(t) => Some(t),
        ToolResultContent::Blocks(b) => {
            b.iter().find_map(|x| x.get("text").and_then(Value::as_str))
        }
    }
}
fn running_cell(c: &ToolResultContent) -> Option<u64> {
    leading_text(c)?
        .strip_prefix(RUNNING_STATUS)?
        .lines()
        .next()?
        .trim()
        .parse()
        .ok()
}
pub(super) fn result(
    state: &State,
    revival: (&AgentEventPublisher, &Cursor),
    id: &str,
    name: &str,
    content: ToolResultContent,
    is_error: bool,
    meta: Option<&Value>,
) -> StdResult<ContentBlock, ToolResultContent> {
    let Some(j) = &state.async_cells else {
        return Err(content);
    };
    let mk = |k: &str, c, s| ContentBlock::tool_result_with_status(k, c, s);
    if name == "exec" && !is_error {
        let Some(cell) = running_cell(&content) else {
            return Err(content);
        };
        enroll(j, id.to_owned(), Work::Cell(cell));
        return Ok(mk(id, content, S::Running));
    }
    if detached(meta) {
        revive_one(state, j, id, name, revival);
        return Ok(mk(id, content, S::Running));
    }
    let m = meta.filter(|_| name == ASYNC_WAIT_TOOL_NAME);
    let Some(call) = m.and_then(|m| m.get(CALL)).and_then(Value::as_str) else {
        return Err(content);
    };
    let quiet = meta.is_some_and(|m| m.get(QUIET).is_some());
    let running = !quiet && running_cell(&content).is_some();
    if quiet || (running && leading_text(&content).is_some_and(|t| unchanged_yield(t, None))) {
        let w = meta
            .and_then(|m| m.get(WAITED))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        return Ok(ContentBlock::tool_result(
            id,
            format!("No news. The wait ended after {w} seconds."),
            false,
        ));
    }
    if !running {
        j.update(|b| b.jobs.remove(call));
    }
    let status = if running {
        S::Running
    } else if is_error {
        S::Failed
    } else {
        S::Completed
    };
    let late = mk(call, content, status);
    let mut answer = ContentBlock::tool_result(id, "A result arrived.", false);
    if let ToolResult { extra, .. } = &mut answer {
        extra.insert(
            LATE.into(),
            serde_json::to_value(&late).expect("content blocks serialize"),
        );
    }
    Ok(answer)
}
fn take_late(b: &mut ContentBlock) -> Option<ContentBlock> {
    let ToolResult { extra, .. } = b else {
        return None;
    };
    serde_json::from_value(extra.remove(LATE)?).ok()
}
pub(super) fn expand(results: &mut Vec<ContentBlock>) {
    let mut late = Vec::<ContentBlock>::new();
    for block in results.iter_mut().filter_map(take_late) {
        if let ToolResult {
            tool_use_id: id, ..
        } = &block
        {
            late.retain(|e| !matches!(e, ToolResult { tool_use_id: o, .. } if o == id));
        }
        late.push(block);
    }
    results.extend(late);
}
pub(super) async fn hold(
    state: &State,
    cursor: &Cursor,
    events: &AgentEventPublisher,
    cancel: &Cancellation,
) -> Option<Held> {
    let j = state.async_cells.as_ref()?;
    let handler = state.handlers.get(ASYNC_WAIT_TOOL_NAME)?;
    let (call, _) = pick(j, None)?;
    let (tx, mut updates) = nanocode_sync::mpsc::unbounded_channel();
    let mut inv = state.invocation(&call, events, cursor);
    inv.progress = Some(ClaudeToolProgress(tx));
    let mut live = LiveNestedCalls {
        state,
        events,
        model_call_index: cursor.index,
        fallback_parent: &call,
        open: Vec::new(),
        completed: HashSet::new(),
        unknown: Vec::new(),
    };
    let mut waiting = handler(json!({ "timeout_seconds": HOLD_SLICE_SECONDS }), inv);
    let outcome = loop {
        nanocode_sync::select! {
            Some(u) = updates.recv() => live.publish(u),
            o = &mut waiting => break Some(o),
            () = cancel.cancelled() => break None,
        }
    };
    while let Ok(u) = updates.try_recv() {
        live.publish(u);
    }
    let Ok(o) = outcome? else {
        j.update(|b| b.jobs.remove(&call));
        return Some(Held::Quiet);
    };
    let mut blk = result(
        state,
        (events, cursor),
        &call,
        ASYNC_WAIT_TOOL_NAME,
        o.content,
        o.is_error,
        o.metadata.as_ref(),
    )
    .ok()?;
    Some(take_late(&mut blk).map_or(Held::Quiet, Held::Late))
}
