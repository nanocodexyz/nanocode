use crate::{
    ClaudeNestedToolUpdate, ClaudeToolInvocation, ClaudeToolProgress, ClaudeToolReply, ClaudeTools,
    ToolDefinition, ToolResultContent,
    agent::TOOL_RESULT_TOKEN_LIMIT,
    prompt::{AUDIO_UNSUPPORTED, IMAGE_FILE_UNSUPPORTED, IMAGE_UNPROCESSABLE},
};
use nanocode_agent_core::{AgentHandle, NanocodeError, Origin, Result};
use nanocode_tool_host::{
    SessionEnvironment, ToolContext, ToolDefinition as RuntimeDefinition, ToolInput, ToolOutput,
    Tools,
    contract::{ToolOutputBody, ToolOutputContent},
    embedded::{
        CodeModeExecution, CodeModeObserver, CodeModeUpdate, NestedToolCall, OwnedToolContext,
    },
    runtime::ToolRuntime,
};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc};
const SURFACED_DOCUMENTS: usize = 4;
const SURFACED_IMAGES: usize = 20;
const HELD_POLL: std::time::Duration = std::time::Duration::from_secs(2);
const MAX_HELD_ERRORS: u32 = 15;
const MONITOR_MAX_TIMEOUT_MS: u64 = 600_000;
const WAKEUP_DELAY_SECONDS: std::ops::RangeInclusive<f64> = 60.0..=3600.0;
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolSurface {
    CodeMode,
    Direct,
    DirectWithCodeFallback,
}
impl ToolSurface {
    pub(crate) fn configure_tools(self, tools: Tools) -> nanocode_tool_host::ToolsBuilder {
        match self {
            Self::Direct => tools
                .into_builder()
                .exposure(nanocode_tool_host::ToolExposure::DirectOnly),
            Self::DirectWithCodeFallback => tools
                .with_direct_code_fallback(crate::code_mode_policy::HAND_TOOLS.map(str::to_owned))
                .into_builder(),
            Self::CodeMode => tools.into_builder(),
        }
    }
}
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct InstallMode {
    pub(crate) headless: bool,
    pub(crate) host_reinvokes_root: bool,
}
pub(crate) fn calling_session(
    fixed: Option<&SessionEnvironment>,
    context: ToolContext<'_>,
) -> Option<SessionEnvironment> {
    fixed.cloned().or_else(|| {
        (!crate::sim::mutated(crate::sim::Mutation::HandEnvironmentIgnored))
            .then(|| SessionEnvironment::new(context.session_id(), context.root_session_id()))
    })
}
fn exec_schema(cell_yield: Option<std::time::Duration>) -> Arc<Value> {
    type Schema = (std::time::Duration, Arc<Value>);
    static DEFAULT: std::sync::LazyLock<Arc<Value>> = std::sync::LazyLock::new(|| {
        build_exec_schema(nanocode_tool_host::code_mode_spec::DEFAULT_YIELD)
    });
    static LATEST: std::sync::LazyLock<nanocode_sync::Atom<Option<Schema>>> =
        std::sync::LazyLock::new(nanocode_sync::Atom::default);
    let Some(after) = cell_yield else {
        return Arc::clone(&DEFAULT);
    };
    if let Some(schema) = LATEST.read(|l| {
        l.as_ref()
            .filter(|(k, _)| *k == after)
            .map(|(_, s)| Arc::clone(s))
    }) {
        return schema;
    }
    let schema = build_exec_schema(after);
    LATEST.set(Some((after, Arc::clone(&schema))));
    schema
}
fn build_exec_schema(after: std::time::Duration) -> Arc<Value> {
    Arc::new(json!({
        "type": "object",
        "properties": {
            "code": {"type": "string", "description": "JavaScript source to evaluate."},
            "yield_time_ms": {"type": "number", "description": format!("Same as the pragma's `yield_time_ms`: how long to wait before a script that is still running yields. Defaults to {} ms.", after.as_millis())},
            "max_output_tokens": {"type": "number", "description": "Same as the pragma's `max_output_tokens`: the token budget for this call's direct results. Omit for no budget of its own."}
        },
        "required": ["code"],
        "additionalProperties": false,
    }))
}
fn shared_description(name: &str, description: String) -> Arc<str> {
    static DESCRIPTIONS: std::sync::LazyLock<
        nanocode_sync::Atom<std::collections::HashMap<String, Arc<str>>>,
    > = std::sync::LazyLock::new(nanocode_sync::Atom::default);
    if let Some(shared) =
        DESCRIPTIONS.read(|k| k.get(name).filter(|s| ***s == *description).cloned())
    {
        return shared;
    }
    let shared: Arc<str> = Arc::from(description);
    DESCRIPTIONS.update(|k| {
        k.insert(name.to_owned(), Arc::clone(&shared));
    });
    shared
}
struct ExecDescription {
    source: Arc<str>,
    shared: Arc<str>,
}
fn exec_description(description: &Arc<str>) -> Arc<str> {
    static LATEST: std::sync::LazyLock<nanocode_sync::Atom<Option<ExecDescription>>> =
        std::sync::LazyLock::new(nanocode_sync::Atom::default);
    if let Some(shared) = LATEST.read(|l| {
        l.as_ref()
            .filter(|e| Arc::ptr_eq(&e.source, description))
            .map(|e| Arc::clone(&e.shared))
    }) {
        return shared;
    }
    let shared = shared_description(
        "exec",
        format!(
            "{description}\n\nPass the complete JavaScript source as the `code` string. `yield_time_ms` and `max_output_tokens` may be given as arguments beside `code` instead of in the pragma.\n\nImages reach you at the size the model accepts, whatever their `detail`; an image `file_id` arrives as a note that it was omitted. A result keeps at most {TOOL_RESULT_TOKEN_LIMIT} tokens of text (about 4 characters each), cut in the middle at `\u{2026}N tokens truncated\u{2026}`."
        ),
    );
    LATEST.set(Some(ExecDescription {
        source: Arc::clone(description),
        shared: Arc::clone(&shared),
    }));
    shared
}
pub fn install_shared_tools(
    workspace: PathBuf,
    handle: &AgentHandle,
    selected: Tools,
) -> Result<ClaudeTools> {
    install(&selected, workspace, handle, InstallMode::default())
}
pub(super) fn install(
    tools: &Tools,
    workspace: PathBuf,
    handle: &AgentHandle,
    mode: InstallMode,
) -> Result<ClaudeTools> {
    let tools = tools
        .clone()
        .for_session(&handle.session_environment())
        .for_backend(handle.session_id(), "claude")
        .headless_exec_description(mode.headless)
        .with_code_mode_policy(crate::code_mode_policy::claude_tool_policy());
    let runtime = Arc::new(ToolRuntime::new_with_tools(
        workspace.clone(),
        Vec::new(),
        &tools,
    ));
    let guard = Arc::new(RuntimeGuard {
        control: runtime.control(),
        #[cfg(not(target_family = "wasm"))]
        cancel_on_drop: !tools.has_code_mode_host(),
    });
    let mut native = ClaudeTools::new();
    if cfg!(target_family = "wasm") || tools.has_code_mode_host() {
        let g = Arc::clone(&guard);
        native = native.adapter_shutdown(move || {
            let g = Arc::clone(&g);
            async move { g.control.cancel().await }
        });
        native.shared_shutdown = native.adapter_shutdown.last().cloned();
    }
    let (r1, r2, r3) = (
        Arc::clone(&runtime),
        Arc::clone(&runtime),
        Arc::clone(&runtime),
    );
    native.nested_tools = Some(Arc::new(move |name| r1.contains(name)));
    native.recovery = Some(Arc::new(move |name, inv| {
        let (r, name) = (Arc::clone(&r2), name.to_owned());
        Box::pin(async move { Call::recover(&r, &name, &inv).await })
    }));
    native.abandon = Some(Arc::new(move |call_id| {
        let r = Arc::clone(&r3);
        Box::pin(async move { r.abandon(&call_id).await })
    }));
    let (g1, g2, g3) = (Arc::clone(&guard), Arc::clone(&guard), Arc::clone(&guard));
    native.code_turn_preempt.push(Arc::new(move || {
        let g = Arc::clone(&g1);
        Box::pin(async move { g.control.preempt_turn().await })
    }));
    native.code_quiet.push(Arc::new(move || g2.control.quiet()));
    native.code_turn_settle.push(Arc::new(move || {
        let g = Arc::clone(&g3);
        Box::pin(async move { g.control.settle_preempt() })
    }));
    native.code_turn_cleanup.push(Arc::new(move |progress| {
        let g = Arc::clone(&guard);
        Box::pin(async move {
            g.control
                .cancel_turn_with_updates(&mut Progress(Some(&progress)))
                .await;
            g.control.begin_turn();
        })
    }));
    let cell_yield = tools.cell_yield();
    let subagent = handle.origin() == Origin::Subagent;
    let subagent_hold = mode.host_reinvokes_root && subagent;
    let held = (tools.has_code_mode_host() && ((mode.headless && !subagent) || subagent_hold))
        .then(Arc::<Watches>::default);
    if !tools.has_code_mode_host() {
        native = catalog(native, &runtime, handle.session_id(), cell_yield, None)?;
    } else {
        let (dyn_rt, sid, watches) = (
            Arc::clone(&runtime),
            handle.session_id().to_owned(),
            held.clone(),
        );
        let direct = tools.exposure() == nanocode_tool_host::ToolExposure::DirectOnly;
        native = native.dynamic_tools(move || {
            catalog(ClaudeTools::new(), &dyn_rt, &sid, cell_yield, direct.then_some(watches.as_ref())).unwrap_or_else(|error| {
                nanocode_trace::warn!(target: "nanocode_claude", %error, "direct hand tools are unavailable");
                ClaudeTools::new()
            })
        });
        let (ready_rt, ready_sid) = (Arc::clone(&runtime), handle.session_id().to_owned());
        native = native.tools_ready(move || {
            ready_rt
                .try_model_specs(&ready_sid)
                .map(|_| ())
                .map_err(NanocodeError::InvalidRequest)
        });
    }
    if let Some(watches) = held {
        native = hold_hand_jobs(
            native,
            &runtime,
            handle.session_id(),
            cell_yield.unwrap_or(nanocode_tool_host::code_mode_spec::DEFAULT_YIELD),
            watches,
            subagent_hold,
        );
    }
    native.shared_catalog = Some((tools, workspace, handle.clone(), mode));
    Ok(native)
}
fn hold_hand_jobs(
    native: ClaudeTools,
    runtime: &Arc<ToolRuntime>,
    session_id: &str,
    wait: std::time::Duration,
    watches: Arc<Watches>,
    subagent_hold: bool,
) -> ClaudeTools {
    let steer: Arc<nanocode_sync::Atom<Option<crate::agent::Steer>>> = Arc::default();
    let (bound, runtime, session_id) = (
        Arc::clone(&steer),
        Arc::clone(runtime),
        Arc::<str>::from(session_id),
    );
    native
        .agent_bound(move |_, steer| { bound.set(Some(Arc::clone(steer))); })
        .turn_hold(move |mut steered| {
            let (runtime, session_id, steer, watches) = (Arc::clone(&runtime), Arc::clone(&session_id), Option::clone(&steer.get()), Arc::clone(&watches));
            async move {
                let steerable = subagent_hold || !crate::sim::mutated(crate::sim::Mutation::HeadlessHandHoldIgnoresSteer);
                let mut errors = 0_u32;
                loop {
                    let mut wait = watches.left().map_or(wait, |left| left.min(wait));
                    if steerable { wait = wait.min(HELD_POLL); }
                    let jobs = match runtime.hand_notices(&session_id, wait).await {
                        Ok(jobs) => { errors = 0; jobs }
                        Err(error) => {
                            nanocode_trace::warn!(target: "nanocode_claude", %error, "background job notices from the hand are unavailable");
                            if !subagent_hold {
                                errors += 1;
                                if errors >= MAX_HELD_ERRORS { return; }
                            }
                            nanocode_platform::sleep(HELD_POLL).await;
                            if steered.has_changed().unwrap_or(true) { return; }
                            continue;
                        }
                    };
                    let notices = watches.notices(&runtime, &session_id, jobs.notices).await;
                    let prompt = notices.is_empty().then(|| watches.due()).flatten();
                    if notices.is_empty() && prompt.is_none() {
                        if steerable && steered.has_changed().unwrap_or(true) { return; }
                        if jobs.busy { continue; }
                        match watches.left() {
                            Some(left) => nanocode_sync::select! {
                                _ = steered.changed(), if steerable => return,
                                () = nanocode_platform::sleep(left) => continue,
                            },
                            None => return,
                        }
                    }
                    let Some(steer) = steer else {
                        nanocode_trace::warn!(target: "nanocode_claude", "background job notices found no bound agent");
                        return;
                    };
                    for notice in notices {
                        if !steer(crate::notification::reminder(&notice)).await {
                            nanocode_trace::debug!("background job notice found no running turn");
                        }
                    }
                    if let Some(prompt) = prompt && !steer(prompt).await {
                        nanocode_trace::debug!("scheduled wakeup found no running turn");
                    }
                    return;
                }
            }
        })
}
#[derive(Default)]
struct Watches {
    monitors: nanocode_sync::Atom<Vec<Monitor>>,
    polls: std::sync::atomic::AtomicU64,
    wakeup: nanocode_sync::Atom<Option<Wakeup>>,
}
#[derive(Clone)]
struct Monitor {
    call_id: String,
    description: String,
    events: u64,
    id: String,
    model: String,
    output: String,
    read: u64,
    started: std::time::SystemTime,
    timeout_ms: u64,
}
#[derive(Clone)]
struct Wakeup {
    at: std::time::SystemTime,
    prompt: String,
}
impl Watches {
    fn left(&self) -> Option<std::time::Duration> {
        self.wakeup.read(|w| {
            w.as_ref().map(|w| {
                w.at.duration_since(nanocode_platform::system_time())
                    .unwrap_or_default()
            })
        })
    }
    fn due(&self) -> Option<String> {
        let now = nanocode_platform::system_time();
        self.wakeup.update(|w| {
            w.as_ref()
                .is_some_and(|w| w.at <= now)
                .then(|| w.take().map(|w| w.prompt))
                .flatten()
        })
    }
    async fn notices(
        &self,
        runtime: &ToolRuntime,
        session_id: &str,
        notices: Vec<String>,
    ) -> Vec<String> {
        let mut texts = Vec::new();
        for monitor in self.monitors.get().iter() {
            let poll = self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let Some((events, read)) = monitor_events(runtime, session_id, monitor, poll).await
            else {
                continue;
            };
            let delivered = u64::from(!events.is_empty());
            self.monitors.update(|ms| {
                if let Some(k) = ms.iter_mut().find(|k| k.id == monitor.id) {
                    k.read += read;
                    k.events += delivered;
                }
            });
            if !events.is_empty() {
                texts.push(monitor_notification(monitor, &events));
            }
        }
        for notice in notices {
            let ended = self.monitors.update(|ms| {
                let at = ms
                    .iter()
                    .position(|m| notice.contains(&format!("<task-id>{}</task-id>", m.id)))?;
                Some(ms.remove(at))
            });
            texts.push(match ended {
                Some(m) if monitor_expired(&m) => monitor_notification(&m, &monitor_expiry(&m)),
                _ => notice,
            });
        }
        texts
    }
}
fn watch_tools(
    native: ClaudeTools,
    runtime: &Arc<ToolRuntime>,
    watches: &Arc<Watches>,
) -> ClaudeTools {
    let monitor = crate::upstream::tool_definition("Monitor")
        .expect("upstream Monitor definition")
        .clone();
    let wakeup = crate::upstream::tool_definition("ScheduleWakeup")
        .expect("upstream ScheduleWakeup definition")
        .clone();
    let (runtime, started, scheduled) = (
        Arc::clone(runtime),
        Arc::clone(watches),
        Arc::clone(watches),
    );
    native
        .tool_with_context(monitor, move |input, inv| {
            let (r, w) = (Arc::clone(&runtime), Arc::clone(&started));
            async move { start_monitor(&r, &w, &input, &inv).await }
        })
        .tool_with_context(wakeup, move |input, _| {
            let w = Arc::clone(&scheduled);
            async move { schedule_wakeup(&w, &input) }
        })
}
async fn start_monitor(
    runtime: &ToolRuntime,
    watches: &Watches,
    input: &Value,
    invocation: &ClaudeToolInvocation,
) -> std::result::Result<ClaudeToolReply, String> {
    if input.get("ws").is_some() {
        return Err("Monitor cannot open a WebSocket here: this hand runs commands only, so watch the source with a `command`.".into());
    }
    let command = input
        .get("command")
        .and_then(Value::as_str)
        .ok_or("Monitor needs a `command`.")?;
    let description = input
        .get("description")
        .and_then(Value::as_str)
        .ok_or("Monitor needs a `description`.")?;
    let timeout_ms = match input.get("timeout_ms") {
        Some(t) => t
            .as_u64()
            .or_else(|| {
                t.as_f64()
                    .filter(|n| n.is_finite() && *n >= 1.0)
                    .map(|n| n.round().min(u64::MAX as f64) as u64)
            })
            .ok_or("`timeout_ms` must be a positive number of milliseconds.")?,
        None => nanocode_backend_claude_tools::upstream::tool("Monitor")
            .input_schema()
            .as_value()
            .pointer("/properties/timeout_ms/default")
            .and_then(Value::as_u64)
            .expect("upstream Monitor default timeout"),
    }
    .min(MONITOR_MAX_TIMEOUT_MS);
    let bash = json!({"command": command, "description": description, "run_in_background": true, "timeout": timeout_ms});
    let call_id = format!("{}/start", invocation.call_id);
    let context = tool_context_as(invocation, &call_id).with_run_time(Some(
        nanocode_backend_claude_tools::tools::bash::direct_run_time(&bash),
    ));
    let raw = serde_json::value::to_raw_value(&bash).map_err(|e| e.to_string())?;
    let mut output = runtime
        .execute_tool("Bash", ToolInput::Function(raw), context)
        .await
        .map_err(|e| e.to_string())?;
    if !output.success {
        return tool_reply(output);
    }
    let started = output.take_structured_result();
    let (Some(id), Some(file)) = (
        started.get("task_id").and_then(Value::as_str),
        started.get("output_file").and_then(Value::as_str),
    ) else {
        return Err(format!(
            "Monitor did not start: the hand's Bash returned no background task and output file ({started})."
        ));
    };
    let monitor = Monitor {
        call_id: invocation.call_id.clone(),
        description: description.to_owned(),
        events: 0,
        id: id.to_owned(),
        model: invocation.model.clone(),
        output: file.to_owned(),
        read: 0,
        started: nanocode_platform::system_time(),
        timeout_ms,
    };
    watches.monitors.update(|ms| ms.push(monitor.clone()));
    Ok(ClaudeToolReply {
        content: ToolResultContent::Text(format!(
            "Monitor started (task {id}, expires in {} unless the source ends first; you get one notice at expiry \u{2014} re-arm if you still need the watch). You will be notified on each event. Keep working \u{2014} do not poll or sleep. An event that arrives after your reply is not the user's reply.",
            whole_time(timeout_ms)
        )),
        is_error: false,
        metadata: None,
        structured_result: Some(json!({"taskId": id, "timeoutMs": timeout_ms})),
    })
}
async fn monitor_events(
    runtime: &ToolRuntime,
    session_id: &str,
    monitor: &Monitor,
    poll: u64,
) -> Option<(String, u64)> {
    let input = json!({
        "command": format!(
            "tail -c +{} '{}' | head -c {}",
            monitor.read + 1,
            monitor.output.replace('\'', "'\\''"),
            nanocode_backend_claude_tools::tools::bash::MAX_STREAM_BYTES
        ),
        "description": format!("Read new output of monitor {}", monitor.id),
    });
    let call_id = format!("{}/poll-{poll}", monitor.call_id);
    let context = ToolContext::new(&monitor.model, session_id, &call_id, &[], usize::MAX)
        .with_run_time(Some(
            nanocode_backend_claude_tools::tools::bash::direct_run_time(&input),
        ));
    let raw = serde_json::value::to_raw_value(&input).ok()?;
    let mut output = match runtime
        .execute_tool("Bash", ToolInput::Function(raw), context)
        .await
    {
        Ok(o) => o,
        Err(error) => {
            nanocode_trace::warn!(target: "nanocode_claude", %error, task_id = %monitor.id, "monitor output could not be read from the hand");
            return None;
        }
    };
    let result = output.take_structured_result();
    let stdout = result.get("stdout").and_then(Value::as_str)?;
    let end = stdout.rfind('\n').map_or(0, |at| at + 1);
    let events = stdout[..end]
        .lines()
        .filter(|l| {
            !l.trim().is_empty() && !nanocode_backend_claude_tools::tools::bash::closes_output(l)
        })
        .collect::<Vec<_>>()
        .join("\n");
    Some((events, end as u64))
}
fn monitor_notification(monitor: &Monitor, event: &str) -> String {
    let escape = |t: &str| {
        t.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    format!(
        "<task-notification>\n<task-id>{}</task-id>\n<summary>Monitor event: \"{}\"</summary>\n<event>{}</event>\n</task-notification>",
        monitor.id,
        escape(&monitor.description),
        escape(event)
    )
}
fn monitor_expired(monitor: &Monitor) -> bool {
    nanocode_platform::system_time()
        .duration_since(monitor.started)
        .is_ok_and(|e| e.as_millis() >= u128::from(monitor.timeout_ms))
}
fn monitor_expiry(monitor: &Monitor) -> String {
    let after = whole_time(monitor.timeout_ms);
    match monitor.events {
        0 => format!(
            "[Monitor expired after {after} with no events delivered. Re-arm it if you still need the watch \u{2014} and widen the filter if silence was unexpected.]"
        ),
        1 => format!(
            "[Monitor expired after {after} with 1 event delivered. Re-arm it if you still need the watch.]"
        ),
        n => format!(
            "[Monitor expired after {after} with {n} events delivered. Re-arm it if you still need the watch.]"
        ),
    }
}
fn whole_time(ms: u64) -> String {
    let s = ms / 1000;
    [(s / 3600, "h"), (s / 60 % 60, "m"), (s % 60, "s")]
        .into_iter()
        .filter(|(c, _)| *c > 0)
        .map(|(c, u)| format!("{c}{u}"))
        .collect::<Vec<_>>()
        .join(" ")
}
fn schedule_wakeup(
    watches: &Watches,
    input: &Value,
) -> std::result::Result<ClaudeToolReply, String> {
    let outcome = "Then write the loop's outcome for the user as ordinary visible response text \u{2014} and end the turn.";
    if input.get("stop").and_then(Value::as_bool) == Some(true) {
        let cancelled = watches.wakeup.update(Option::take).is_some();
        let text = if cancelled {
            format!(
                "Loop stopped \u{2014} cancelled 1 pending wakeup(s); no further dynamic-loop wakeups scheduled. If you armed a Monitor for this loop, TaskStop it now. {outcome}"
            )
        } else {
            format!(
                "Loop stopped \u{2014} any dynamic loop in this session is ended; there was no pending wakeup to cancel. If you armed a Monitor for this loop, TaskStop it now. {outcome}"
            )
        };
        return Ok(ClaudeToolReply {
            content: ToolResultContent::Text(text),
            is_error: false,
            metadata: None,
            structured_result: Some(json!({
                "cancelledWakeups": u8::from(cancelled),
                "clampedDelaySeconds": 0,
                "scheduledFor": 0,
                "stopped": true,
                "wasClamped": false,
            })),
        });
    }
    let (Some(delay), Some(_)) = (
        input.get("delaySeconds").and_then(Value::as_f64),
        input.get("reason").and_then(Value::as_str),
    ) else {
        return Err("`delaySeconds` and `reason` are required when `stop` is not true.".into());
    };
    let prompt = input
        .get("prompt")
        .and_then(Value::as_str)
        .ok_or("`prompt` is required when `stop` is not true.")?;
    let clamped = delay.clamp(*WAKEUP_DELAY_SECONDS.start(), *WAKEUP_DELAY_SECONDS.end());
    let at = nanocode_platform::system_time() + std::time::Duration::from_secs_f64(clamped);
    watches.wakeup.set(Some(Wakeup {
        at,
        prompt: prompt.to_owned(),
    }));
    let note = if clamped == delay {
        String::new()
    } else {
        format!(" (clamped to {clamped}s from your requested value)")
    };
    let unix = at
        .duration_since(nanocode_platform::UNIX_EPOCH)
        .unwrap_or_default();
    let day = (unix.as_secs() as i64 + i64::from(nanocode_platform::utc_offset_seconds(at)))
        .rem_euclid(86_400);
    Ok(ClaudeToolReply {
        content: ToolResultContent::Text(format!(
            "Next wakeup scheduled for {:02}:{:02}:{:02} (in {}s){note}. If you owe the user a status update this tick, write it now as ordinary response text; then end the turn \u{2014} the harness re-invokes you when the wakeup fires or a task-notification arrives.",
            day / 3600,
            day / 60 % 60,
            day % 60,
            clamped.round()
        )),
        is_error: false,
        metadata: None,
        structured_result: Some(
            json!({"clampedDelaySeconds": clamped, "scheduledFor": unix.as_millis() as u64, "wasClamped": clamped != delay}),
        ),
    })
}
fn catalog(
    mut native: ClaudeTools,
    runtime: &Arc<ToolRuntime>,
    session_id: &str,
    cell_yield: Option<std::time::Duration>,
    watches: Option<Option<&Arc<Watches>>>,
) -> Result<ClaudeTools> {
    for definition in flatten(runtime.model_specs(session_id)) {
        let strict = matches!(&definition, RuntimeDefinition::Function { strict: true, parameters, .. } if !recursive_schema(parameters.as_value())).then_some(true);
        let (name, description, input_schema, call) = match definition {
            RuntimeDefinition::Custom {
                name, description, ..
            } if &*name == "exec" => (
                name,
                exec_description(&description),
                exec_schema(cell_yield).into(),
                Call::Exec,
            ),
            RuntimeDefinition::Function {
                name,
                description,
                parameters,
                ..
            } if &*name == "wait" => (name, description, parameters, Call::Wait),
            RuntimeDefinition::Function {
                name,
                description,
                parameters,
                ..
            } => {
                let call = Call::Function(Arc::from(name.as_ref()));
                (name, description, parameters, call)
            }
            RuntimeDefinition::ToolSearch {
                description,
                parameters,
                ..
            } => (
                "tool_search".into(),
                description,
                parameters,
                Call::Function(Arc::from("tool_search")),
            ),
            other => {
                return Err(NanocodeError::InvalidRequest(format!(
                    "Claude requires a function tool; `{}` cannot be installed directly",
                    other.name()
                )));
            }
        };
        let tool_name = name.to_string();
        native.shared_tool_names.insert(tool_name.clone());
        if matches!(call, Call::Exec) {
            native.cells.insert(tool_name.clone());
        }
        let definition = ToolDefinition {
            description,
            name: tool_name,
            input_schema,
            strict,
            defer_loading: false,
            cache_control: None,
        };
        let runtime = Arc::clone(runtime);
        native = native.tool_with_context(definition, move |input, inv| {
            let (r, call) = (Arc::clone(&runtime), call.clone());
            async move { call.run(&r, input, &inv).await }
        });
    }
    if let Some(Some(watches)) = watches
        && native.shared_tool_names.contains("Bash")
    {
        native = watch_tools(native, runtime, watches);
    }
    Ok(native)
}
#[derive(Clone)]
enum Call {
    Exec,
    Wait,
    Function(Arc<str>),
}
struct RuntimeGuard {
    control: nanocode_tool_host::runtime::ToolRuntimeControl,
    #[cfg(not(target_family = "wasm"))]
    cancel_on_drop: bool,
}
#[cfg(not(target_family = "wasm"))]
impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        if !self.cancel_on_drop {
            return;
        }
        let control = self.control.clone();
        if let Ok(runtime) = nanocode_platform::Handle::try_current() {
            runtime.spawn(async move { control.cancel().await });
        }
    }
}
impl Call {
    async fn run(
        self,
        runtime: &ToolRuntime,
        input: Value,
        invocation: &ClaudeToolInvocation,
    ) -> std::result::Result<ClaudeToolReply, String> {
        let context = tool_context_as(invocation, &invocation.call_id);
        let mut progress = Progress(invocation.progress.as_ref());
        let execution = match self {
            Self::Exec => {
                let code = input
                    .get("code")
                    .and_then(Value::as_str)
                    .ok_or("exec requires a `code` string")?;
                let code = nanocode_tool_host::code_mode::source_with_options(
                    code,
                    input.get("yield_time_ms"),
                    input.get("max_output_tokens"),
                )?;
                runtime
                    .execute_code_owned_with_updates(
                        &code,
                        OwnedToolContext::from_context(context),
                        &mut progress,
                    )
                    .await
            }
            Self::Wait => {
                runtime
                    .wait_for_code_with_updates(&input.to_string(), context, &mut progress)
                    .await
            }
            Self::Function(name) => {
                let context = if &*name == "Bash" {
                    context.with_run_time(Some(
                        nanocode_backend_claude_tools::tools::bash::direct_run_time(&input),
                    ))
                } else {
                    context
                };
                let recorded = invocation.recorded_input.as_ref().and_then(|r| {
                    nanocode_tools::SharedJson::new(r.owner().clone(), r.range()).ok()
                });
                let input = match recorded {
                    Some(recorded) => {
                        drop(input);
                        ToolInput::SharedFunction(recorded)
                    }
                    None => {
                        let raw = nanocode_agent_core::events::exact_raw_value(&input)
                            .map_err(|e| e.to_string())?;
                        drop(input);
                        ToolInput::Function(raw)
                    }
                };
                return tool_reply(
                    runtime
                        .execute_tool(&name, input, context)
                        .await
                        .map_err(|e| e.to_string())?,
                );
            }
        }
        .map_err(|e| e.to_string())?;
        Ok(code_reply(execution, &invocation.call_id))
    }
    async fn recover(
        runtime: &ToolRuntime,
        name: &str,
        invocation: &ClaudeToolInvocation,
    ) -> std::result::Result<ClaudeToolReply, String> {
        let context = tool_context_as(invocation, &invocation.call_id);
        if matches!(name, "exec" | "wait") {
            return match runtime.recover_code(context).await {
                Ok(Some(exec)) => Ok(code_reply(exec, &invocation.call_id)),
                Ok(None) => Err("not recovered".into()),
                Err(e) if e.is_unsent() => Err(crate::agent::NOT_DISPATCHED.into()),
                Err(e) => Err(e.to_string()),
            };
        }
        match runtime.recover_tool(name, context).await {
            Some(output) => tool_reply(output),
            None => Err("not recovered".into()),
        }
    }
}
fn tool_context_as<'a>(invocation: &'a ClaudeToolInvocation, call_id: &'a str) -> ToolContext<'a> {
    ToolContext::new(
        &invocation.model,
        &invocation.session_id,
        call_id,
        &[],
        usize::MAX,
    )
    .with_root_session_id(Some(&invocation.root_session_id))
    .with_turn_id(Some(&invocation.turn_id))
    .with_host_context(invocation.host_context.as_deref())
    .with_instruction_revision(invocation.instruction_revision)
}
pub(crate) fn tool_reply(mut output: ToolOutput) -> std::result::Result<ClaudeToolReply, String> {
    let structured_result = Some(output.take_structured_result());
    let metadata = output
        .metadata
        .take()
        .map(|v| serde_json::from_str(v.get()))
        .transpose()
        .map_err(|e| e.to_string())?;
    Ok(reply(
        output.output,
        output.success,
        metadata,
        structured_result,
    ))
}
struct Progress<'a>(Option<&'a ClaudeToolProgress>);
impl CodeModeObserver for Progress<'_> {
    fn cell_terminated(&mut self, origin_call_id: &str, output: &str) {
        if let Some(p) = self.0 {
            p.update(ClaudeNestedToolUpdate::Terminated {
                call_id: origin_call_id.to_owned(),
                output: output.to_owned(),
            });
        }
    }
    fn update(&mut self, update: CodeModeUpdate<'_>) {
        let Some(progress) = self.0 else {
            return;
        };
        progress.update(match update {
            CodeModeUpdate::NestedCallStarted {
                call_id,
                name,
                input,
            } => ClaudeNestedToolUpdate::Started {
                call_id: call_id.to_owned(),
                name: name.to_owned(),
                input: input.clone(),
            },
            CodeModeUpdate::NestedCallCompleted(call) => ClaudeNestedToolUpdate::Completed(
                nested_call(call, call.input.clone(), call.structured_result.clone()),
            ),
            CodeModeUpdate::Notification(n) => ClaudeNestedToolUpdate::Notification {
                call_id: n.call_id.clone(),
                text: n.text.clone(),
            },
        });
    }
}
fn nested_call(call: &NestedToolCall, input: Value, structured_result: Value) -> Value {
    json!({
        "call_id": call.call_id,
        "name": call.name,
        "input": input,
        "output": call.output,
        "structured_result": structured_result,
        "metadata": call.metadata,
        "success": call.success,
        "started_after_ns": call.started_after_ns,
        "duration_ns": call.duration_ns,
    })
}
fn surface_read_items(
    content: &mut ToolResultContent,
    items: Vec<ToolOutputContent>,
    limit: usize,
    notice: impl FnOnce(usize) -> String,
) {
    if items.is_empty() {
        return;
    }
    if let ToolResultContent::Text(text) = content {
        let text = match std::mem::take(text) {
            t if t.is_empty() => "(no text output)".to_owned(),
            t => t,
        };
        *content = ToolResultContent::Blocks(vec![json!({"type": "text", "text": text})]);
    }
    if let ToolResultContent::Blocks(blocks) = content {
        let omitted = items.len().saturating_sub(limit);
        blocks.extend(items.into_iter().take(limit).map(block));
        if omitted > 0 {
            blocks.push(json!({"type": "text", "text": notice(omitted)}));
        }
    }
}
fn code_reply(mut execution: CodeModeExecution, call_id: &str) -> ClaudeToolReply {
    let mut seen_images: std::collections::HashSet<String> = match &execution.output {
        ToolOutputBody::Content(items) => items
            .iter()
            .filter_map(|i| match i {
                ToolOutputContent::InputImage { image_url, .. } => Some(image_url.clone()),
                _ => None,
            })
            .collect(),
        ToolOutputBody::Text(_) => Default::default(),
    };
    let (mut images, mut documents) = (Vec::new(), Vec::new());
    for item in execution
        .nested_calls
        .iter()
        .filter(|c| c.name == "Read")
        .filter_map(|c| match &c.output {
            ToolOutputBody::Content(items) => Some(items),
            ToolOutputBody::Text(_) => None,
        })
        .flatten()
    {
        match item {
            ToolOutputContent::InputImage { image_url, .. }
                if seen_images.insert(image_url.clone()) =>
            {
                images.push(item.clone())
            }
            ToolOutputContent::InputFile { .. } => documents.push(item.clone()),
            _ => {}
        }
    }
    let calls: Vec<Value> = execution
        .nested_calls
        .iter_mut()
        .map(|call| {
            let (input, sr) = (
                std::mem::take(&mut call.input),
                std::mem::take(&mut call.structured_result),
            );
            nested_call(call, input, sr)
        })
        .collect();
    let mut code = json!({
        "calls": calls,
        "origin_call_id": execution.cell.as_ref().map_or(call_id, |c| c.origin_call_id.as_str()),
        "running": execution.cell.as_ref().is_some_and(|c| c.running),
    });
    if execution.truncated {
        code["truncated"] = Value::Bool(true);
    }
    let mut reply = reply(
        execution.output,
        execution.success,
        Some(json!({"_nanocode_code": code})),
        None,
    );
    if !execution.notifications.is_empty()
        && let ToolResultContent::Text(text) = &mut reply.content
    {
        let body = std::mem::take(text);
        reply.content = ToolResultContent::Blocks(if body.is_empty() {
            Vec::new()
        } else {
            vec![json!({"type": "text", "text": body})]
        });
    }
    if let ToolResultContent::Blocks(blocks) = &mut reply.content {
        blocks.extend(
            execution
                .notifications
                .into_iter()
                .map(|n| json!({"type": "text", "text": n.text})),
        );
    }
    surface_read_items(&mut reply.content, images, SURFACED_IMAGES, |n| {
        format!(
            "[{n} more image(s) from inner Read calls not shown — an exec result surfaces at most {SURFACED_IMAGES} images; read fewer images per call]"
        )
    });
    surface_read_items(&mut reply.content, documents, SURFACED_DOCUMENTS, |n| {
        format!(
            "[{n} more PDF document(s) from inner Read calls not shown \u{2014} an exec result surfaces at most {SURFACED_DOCUMENTS} documents; read fewer PDFs per call]"
        )
    });
    reply
}
fn flatten(definitions: Vec<RuntimeDefinition>) -> Vec<RuntimeDefinition> {
    let mut flat = Vec::new();
    for def in definitions {
        match def {
            RuntimeDefinition::Namespace {
                name: ns, tools, ..
            } => {
                for mut tool in tools {
                    match &mut tool {
                        RuntimeDefinition::Function { name, .. }
                        | RuntimeDefinition::Custom { name, .. } => {
                            *name = format!("{ns}__{name}").into()
                        }
                        _ => continue,
                    }
                    flat.push(tool);
                }
            }
            def => flat.push(def),
        }
    }
    flat
}
pub(crate) fn reply(
    output: ToolOutputBody,
    success: bool,
    metadata: Option<Value>,
    structured_result: Option<Value>,
) -> ClaudeToolReply {
    let content = match output {
        ToolOutputBody::Text(text) => ToolResultContent::Text(text),
        ToolOutputBody::Content(items) => {
            ToolResultContent::Blocks(items.into_iter().map(block).collect())
        }
    };
    ClaudeToolReply {
        content,
        is_error: !success,
        metadata,
        structured_result,
    }
}
fn block(item: ToolOutputContent) -> Value {
    match item {
        ToolOutputContent::InputText { text } => json!({"type": "text", "text": text}),
        ToolOutputContent::InputImage { image_url, .. } => {
            match image_url
                .get(..5)
                .filter(|s| s.eq_ignore_ascii_case("data:"))
                .map(|_| image_url[5..].split_once(";base64,"))
            {
                Some(Some((media_type, data))) => {
                    json!({"type": "image", "source": {"type": "base64", "media_type": media_type, "data": data}})
                }
                Some(None) => json!({"type": "text", "text": IMAGE_UNPROCESSABLE}),
                None => json!({"type": "image", "source": {"type": "url", "url": image_url}}),
            }
        }
        ToolOutputContent::InputImageFile { .. } => {
            json!({"type": "text", "text": IMAGE_FILE_UNSUPPORTED})
        }
        ToolOutputContent::InputAudio { .. } => json!({"type": "text", "text": AUDIO_UNSUPPORTED}),
        ToolOutputContent::InputFile { file_data, .. } => {
            match file_data
                .strip_prefix("data:")
                .and_then(|r| r.split_once(";base64,"))
            {
                Some(("text/plain", data)) => match nanocode_sys::base64::STANDARD.decode(data) {
                    Ok(bytes) => {
                        json!({"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": String::from_utf8_lossy(&bytes)}})
                    }
                    Err(_) => json!({"type": "text", "text": file_data}),
                },
                Some((media_type, data)) => {
                    json!({"type": "document", "source": {"type": "base64", "media_type": media_type, "data": data}})
                }
                None => json!({"type": "document", "source": {"type": "url", "url": file_data}}),
            }
        }
        other => json!({"type": "text", "text": serde_json::to_string(&other).unwrap_or_default()}),
    }
}
fn recursive_schema(schema: &Value) -> bool {
    fn visit(value: &Value, root: &Value, refs: &mut Vec<String>) -> bool {
        match value {
            Value::Object(obj) => {
                if let Some(r) = obj.get("$ref").and_then(Value::as_str)
                    && let Some(ptr) = r.strip_prefix('#')
                    && let Some(target) = root.pointer(ptr)
                {
                    if refs.iter().any(|a| a == r) {
                        return true;
                    }
                    refs.push(r.to_owned());
                    let rec = visit(target, root, refs);
                    refs.pop();
                    if rec {
                        return true;
                    }
                }
                obj.iter().any(|(k, v)| {
                    !matches!(
                        k.as_str(),
                        "$defs" | "definitions" | "const" | "enum" | "default" | "examples"
                    ) && visit(v, root, refs)
                })
            }
            Value::Array(vals) => vals.iter().any(|v| visit(v, root, refs)),
            _ => false,
        }
    }
    visit(schema, schema, &mut Vec::new())
}
