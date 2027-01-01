use crate::anthropic::{self, AnthropicEndpoint};
use crate::durability::{FAMILY, PiCheckpointPayload, decode_messages, join_text, prompt_messages};
use crate::fold::{PiCompacted, PiDecision, PiFold, PiPinnedTemplate};
use crate::google::{self, GoogleEndpoint};
use crate::openai::{self, OpenAiEndpoint};
use crate::prompts::{
    ContextFile, DEFAULT_KEEP_RECENT_TOKENS, DEFAULT_RESERVE_TOKENS, SUMMARIZATION_PROMPT,
    SUMMARIZATION_SYSTEM_PROMPT, SystemPromptOptions, TURN_PREFIX_SUMMARIZATION_PROMPT,
    UPDATE_SUMMARIZATION_PROMPT, build_system_prompt,
};
use crate::sim::{Mutation, mutated};
use crate::tools::{HAND_TOOLS, finalize_contents, parse_data_image, tool_output_to_pi_content};
use crate::types::{
    CacheRetention, PiContent, PiMessage, PiModelResponse, PiToolCall, PiToolSpec, PiUsage,
    ProviderKind, UNPARSED_TOOL_ARGUMENTS_KEY, default_context_window, default_max_output_tokens,
    estimate_messages_tokens, estimate_model_messages_tokens, has_preservable_reasoning,
};
use nanocode_agent_config::configuration::run_failure;
use nanocode_agent_core::{
    Agent, AgentHandle, AgentSessionContext, Capabilities, ForkRequest, HarnessFamily, Lineage,
    ModelSelection, Mutability, NanocodeError, Persistence, Result, SessionCheckpoint, SideAnswer,
    SpawnOptions, Thinking, TurnResult,
    backend::{
        BackendFuture, BackendPrompt, BackendPromptRoute, BackendRuntime, BackendTurn,
        BackendTurnKey, LifecycleBackend,
    },
    events::{AgentEventKind, AgentEventPublisher, AgentEvents},
    input::{Prompt, PromptInput, PromptMessage, UserInput},
};
use nanocode_durability::{
    DurableOwner, EncodedPayload, StoreError, agent_error,
    facts::{
        BlockRef, Decision, EffectResult, Fact, FactLog, Folded, Input, InputKind, Intent,
        IntentTarget, Marker, ModelOut, Outcome, OwnedFact, TurnStatus, commit_fact, fold_facts,
    },
};
use nanocode_http::layer::Sender;
use nanocode_sync::future::{Either, select};
use nanocode_sync::{Atom, Signal, join_in_order};
use nanocode_tool_contracts::{ToolContext, ToolDefinition, ToolInput};
use nanocode_tool_host::deadline::{Deadline, Reminders, admits_incomplete};
use nanocode_tool_host::runtime::ToolRuntime;
use nanocode_types::events::EventPayload;
use serde_json::{Map, Value, json, value::RawValue};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

const OPEN: u8 = 0;
const CLOSING: u8 = 1;
const STOPPED: u8 = 2;

const MAX_ROUNDS: usize = 256;
const MAX_CONTINUATIONS: u32 = 3;
const MAX_OVERFLOW_RECOVERIES: u32 = 2;
const MAX_TRANSCRIPT_BYTES: usize = 400_000;
pub const COMPACTION_TOOL_RESULT_MAX_CHARS: usize = 2_000;
const MAX_IDENTICAL_ERRORS: usize = 8;
const MAX_EVENT_RESULT_BYTES: usize = 64 * 1024;

const EMPTY_RECOVERY: &str = "Your previous response contained no output or tool calls. Continue working on the task or provide your final verified summary.";
const INCOMPLETE_NUDGE: &str = "You indicated work is still unfinished or unverified. Diagnose the blocker and complete and verify the remaining work before finishing.";
const CONTINUE_PROMPT: &str =
    "Output token limit hit. Resume directly — no apology, no recap of what you already wrote.";

fn elapsed_ns(started: nanocode_platform::Instant) -> u64 {
    u64::try_from(nanocode_platform::elapsed(started).as_nanos()).unwrap_or(u64::MAX)
}

fn req_err(msg: impl Into<String>) -> NanocodeError {
    NanocodeError::InvalidRequest(msg.into())
}

fn cancelled_content() -> Vec<PiContent> {
    vec![PiContent::Text {
        text: "Tool call cancelled before completion.".to_owned(),
    }]
}

fn is_context_exceeded(err: &NanocodeError) -> bool {
    let s = err.to_string().to_ascii_lowercase();
    const NEEDLES: [&str; 6] = [
        "context_length_exceeded",
        "prompt is too long",
        "maximum context length",
        "exceed context limit",
        "exceeds the context window",
        "exceeds the maximum number of tokens",
    ];
    NEEDLES.iter().any(|n| s.contains(n))
        || (s.contains("input token count") && s.contains("exceed"))
        || (s.contains("input length") && s.contains("max_tokens") && s.contains("exceed"))
}

pub fn find_compaction_split_index(msgs: &[PiMessage], keep_recent: u64) -> Option<usize> {
    if msgs.len() < 4 {
        return None;
    }
    let (mut kept, mut split) = (0u64, None);
    for idx in (1..msgs.len()).rev() {
        let est = estimate_messages_tokens(&msgs[idx..=idx]);
        if kept + est > keep_recent && split.is_some() {
            break;
        }
        kept = kept.saturating_add(est);
        if matches!(
            msgs[idx],
            PiMessage::User { .. } | PiMessage::Assistant { .. }
        ) {
            split = Some(idx);
        }
    }
    split.filter(|&i| i > 0 && i < msgs.len())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionPlan {
    pub split_idx: usize,
    pub history_start: usize,
    pub turn_start_idx: Option<usize>,
    pub previous_summary: Option<String>,
}

pub fn extract_previous_summary(msg: &PiMessage) -> Option<String> {
    let PiMessage::User { content } = msg else {
        return None;
    };
    let text = join_text(content, "\n");
    let start = text.find("<summary>\n")? + 10;
    let end = text[start..].rfind("\n</summary>")? + start;
    let inner = text[start..end].trim();
    (!inner.is_empty()).then(|| inner.to_owned())
}

pub fn plan_compaction_split(msgs: &[PiMessage], keep_recent: u64) -> Option<CompactionPlan> {
    let split_idx = find_compaction_split_index(msgs, keep_recent)?;
    let previous_summary = msgs.first().and_then(extract_previous_summary);
    let history_start = usize::from(previous_summary.is_some());
    let turn_start_idx = (!matches!(msgs[split_idx], PiMessage::User { .. }))
        .then(|| {
            (history_start..split_idx)
                .rev()
                .find(|&i| matches!(msgs[i], PiMessage::User { .. }))
        })
        .flatten();
    Some(CompactionPlan {
        split_idx,
        history_start,
        turn_start_idx,
        previous_summary,
    })
}

pub fn truncate_tool_result_for_summary(text: &str) -> String {
    let total = text.chars().count();
    if total <= COMPACTION_TOOL_RESULT_MAX_CHARS {
        return text.to_owned();
    }
    let head: String = text
        .chars()
        .take(COMPACTION_TOOL_RESULT_MAX_CHARS)
        .collect();
    let omitted = total - COMPACTION_TOOL_RESULT_MAX_CHARS;
    format!("{head}\n\n[... {omitted} more characters truncated]")
}

fn truncate_transcript(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let head_end = text.floor_char_boundary(max / 3);
    let tail_start = text.ceil_char_boundary(text.len().saturating_sub(max - max / 3));
    let omitted = text
        .len()
        .saturating_sub(head_end + (text.len() - tail_start));
    format!(
        "{}...[{} bytes truncated]...{}",
        &text[..head_end],
        omitted,
        &text[tail_start..]
    )
}

pub fn serialize_messages_for_summary(msgs: &[PiMessage]) -> String {
    let mut parts = Vec::new();
    for msg in msgs {
        match msg {
            PiMessage::User { content } => {
                let t = join_text(content, "");
                if !t.is_empty() {
                    parts.push(format!("[User]: {t}"));
                }
            }
            PiMessage::Assistant { content, .. } => {
                let (mut texts, mut calls) = (Vec::new(), Vec::new());
                for b in content {
                    match b {
                        PiContent::Text { text } if !text.is_empty() => texts.push(text.as_str()),
                        PiContent::ToolCall {
                            name, arguments, ..
                        } => {
                            let args = arguments.as_object().map_or_else(
                                || arguments.to_string(),
                                |o| {
                                    o.iter()
                                        .map(|(k, v)| {
                                            let r = v
                                                .as_str()
                                                .map_or_else(|| v.to_string(), str::to_owned);
                                            format!("{k}={r}")
                                        })
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                },
                            );
                            calls.push(format!("{name}({args})"));
                        }
                        _ => {}
                    }
                }
                if !texts.is_empty() {
                    parts.push(format!("[Assistant]: {}", texts.join("\n")));
                }
                if !calls.is_empty() {
                    parts.push(format!("[Assistant tool calls]: {}", calls.join("; ")));
                }
            }
            PiMessage::ToolResult { content, .. } => {
                let t = join_text(content, "");
                if !t.is_empty() {
                    parts.push(format!(
                        "[Tool result]: {}",
                        truncate_tool_result_for_summary(&t)
                    ));
                }
            }
        }
    }
    truncate_transcript(&parts.join("\n\n"), MAX_TRANSCRIPT_BYTES)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileOps {
    pub read: BTreeSet<String>,
    pub written: BTreeSet<String>,
    pub edited: BTreeSet<String>,
}

fn tag_lines(text: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let Some(s) = text.find(&open) else {
        return Vec::new();
    };
    let rest = &text[s + open.len()..];
    let Some(e) = rest.find(&format!("</{tag}>")) else {
        return Vec::new();
    };
    rest[..e]
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn extract_file_ops(msgs: &[PiMessage], prev: Option<&str>) -> FileOps {
    let mut ops = FileOps::default();
    if let Some(p) = prev {
        ops.read.extend(tag_lines(p, "read-files"));
        ops.edited.extend(tag_lines(p, "modified-files"));
    }
    for msg in msgs {
        let PiMessage::Assistant { content, .. } = msg else {
            continue;
        };
        for block in content {
            let PiContent::ToolCall {
                name, arguments, ..
            } = block
            else {
                continue;
            };
            let Some(path) = arguments.get("path").and_then(Value::as_str) else {
                continue;
            };
            let dst = match name.as_str() {
                "read" => &mut ops.read,
                "write" => &mut ops.written,
                "edit" => &mut ops.edited,
                _ => continue,
            };
            dst.insert(path.to_owned());
        }
    }
    ops
}

pub fn format_file_ops_xml(ops: &FileOps) -> String {
    let modified: BTreeSet<&str> = ops
        .edited
        .iter()
        .chain(&ops.written)
        .map(String::as_str)
        .collect();
    let read_only: Vec<&str> = ops
        .read
        .iter()
        .map(String::as_str)
        .filter(|p| !modified.contains(p))
        .collect();
    let mod_list: Vec<&str> = modified.into_iter().collect();
    let mut out = String::new();
    for (tag, list) in [("read-files", read_only), ("modified-files", mod_list)] {
        if !list.is_empty() {
            out.push_str(&format!("\n\n<{tag}>\n{}\n</{tag}>", list.join("\n")));
        }
    }
    out
}

pub fn build_compaction_prompt(transcript: &str, prev: Option<&str>) -> String {
    match prev {
        Some(p) => format!(
            "<conversation>\n{transcript}\n</conversation>\n\n<previous-summary>\n{p}\n</previous-summary>\n\n{UPDATE_SUMMARIZATION_PROMPT}"
        ),
        None => format!("<conversation>\n{transcript}\n</conversation>\n\n{SUMMARIZATION_PROMPT}"),
    }
}

pub fn build_turn_prefix_prompt(transcript: &str) -> String {
    format!("<conversation>\n{transcript}\n</conversation>\n\n{TURN_PREFIX_SUMMARIZATION_PROMPT}")
}

pub fn validate_compaction_response(resp: &PiModelResponse, label: &str) -> Result<String> {
    if let Some(stop) = resp.stop_reason.as_deref() {
        match stop.to_ascii_lowercase().as_str() {
            "max_tokens" | "maxtokens" | "incomplete" | "length" => {
                return Err(req_err(format!(
                    "{label} failed: generation hit the token cap and the summary is incomplete"
                )));
            }
            "error" => return Err(req_err(format!("{label} failed"))),
            _ => {}
        }
    }
    if !resp.tool_calls().is_empty() {
        return Err(req_err(format!(
            "{label} failed: model attempted a tool call during summarization"
        )));
    }
    let text = resp.text();
    if text.trim().is_empty() {
        return Err(req_err(format!("{label} failed: empty summary response")));
    }
    Ok(text)
}

const fn calibrated_tokens(est: u64, last_in: u64, last_est: u64) -> u64 {
    if last_in > 0 {
        last_in.saturating_add(est.saturating_sub(last_est))
    } else {
        est
    }
}

fn recovery_prompt(text: &str, empty_done: &mut bool, inc_done: &mut bool) -> Option<&'static str> {
    if text.trim().is_empty() && !*empty_done {
        *empty_done = true;
        return Some(EMPTY_RECOVERY);
    }
    if !*inc_done && admits_incomplete(text) {
        *inc_done = true;
        return Some(INCOMPLETE_NUDGE);
    }
    None
}

fn run_started_payload(model: &str, provider: ProviderKind, thinking: Thinking) -> Value {
    let mode = if thinking == Thinking::None {
        "disabled"
    } else {
        match provider {
            ProviderKind::Anthropic if anthropic::supports_adaptive_thinking(model) => "adaptive",
            ProviderKind::OpenAi => "standard",
            ProviderKind::Google if google::uses_google_thinking_level(model) => "level",
            ProviderKind::Anthropic | ProviderKind::Google => "budget",
        }
    };
    json!({
        "model": model,
        "reasoning_mode": mode,
        "effort": thinking.as_str(),
        "transport": provider.transport_label(),
        "orchestration": FAMILY,
    })
}

pub struct DriverConfig {
    pub session_id: String,
    pub lineage: Lineage,
    pub workspace: PathBuf,
    pub model: ModelSelection,
    pub thinking: Thinking,
    pub max_output_tokens: Option<u32>,
    pub context_window: Option<u64>,
    pub auto_compact_window: Option<u64>,
    pub headless: bool,
    pub deadline: Option<Deadline>,
    pub append_system_prompt: Option<String>,
    pub context_files: Vec<ContextFile>,
    pub anthropic: Option<AnthropicEndpoint>,
    pub anthropic_sender: Option<Arc<dyn Sender>>,
    pub openai: Option<OpenAiEndpoint>,
    pub google: Option<GoogleEndpoint>,
    pub google_sender: Option<Arc<dyn Sender>>,
    pub sender: Option<Arc<dyn Sender>>,
    pub runtime: ToolRuntime,
    pub handle: AgentHandle,
    pub durable: Option<Arc<DurableOwner>>,
    pub fact_log: Option<Arc<dyn FactLog>>,
    pub initial_fold: Option<Folded<PiFold>>,
    pub initial_messages: Vec<PiMessage>,
    pub initial_template: Option<PiPinnedTemplate>,
    pub cache_retention: CacheRetention,
    pub initial_last_request_unix_ms: u64,
    pub initial_last_input_tokens: u64,
    pub initial_last_est_tokens: u64,
}

#[derive(Clone)]
struct PendingSteer {
    id: Option<String>,
    prompt: Prompt,
}

#[derive(Clone)]
struct ActiveTurn {
    key: u64,
    cancel: Arc<Signal>,
}

pub struct Inner {
    config: DriverConfig,
    life: AtomicU8,
    busy: AtomicBool,
    thinking: Atom<Thinking>,
    auto_compact: Atom<Option<u64>>,
    messages: Atom<Vec<PiMessage>>,
    folded: Atom<Option<Folded<PiFold>>>,
    active: Atom<Option<ActiveTurn>>,
    steers: Atom<Vec<PendingSteer>>,
    turn_counter: AtomicU64,
    model_calls: AtomicU32,
    last_input_tokens: AtomicU64,
    last_est_tokens: AtomicU64,
    last_request_unix_ms: AtomicU64,
    pinned_template: Atom<Option<PiPinnedTemplate>>,
    last_announced_date: Atom<Option<String>>,
    template_drift_checked: AtomicBool,
    google_round_seq: AtomicU64,
    deadline: Option<Reminders>,
}

#[derive(Clone)]
pub struct Driver {
    inner: Arc<Inner>,
}

impl Driver {
    pub fn new(mut config: DriverConfig) -> Self {
        let msgs = config.initial_messages.clone();
        let round = u64::try_from(msgs.len()).unwrap_or(0);
        let folded = config.initial_fold.take();
        let tpl = config.initial_template.take();
        let date = tpl.as_ref().and_then(|t| t.date.clone());
        let drift_checked = tpl.is_none();
        let (thinking, auto_compact) = (config.thinking, config.auto_compact_window);
        let (in_tok, est_tok, req_ms) = (
            config.initial_last_input_tokens,
            config.initial_last_est_tokens,
            config.initial_last_request_unix_ms,
        );
        let deadline = config.deadline.map(Reminders::new);
        Self {
            inner: Arc::new(Inner {
                config,
                life: AtomicU8::new(OPEN),
                busy: AtomicBool::new(false),
                thinking: Atom::new(thinking),
                auto_compact: Atom::new(auto_compact),
                messages: Atom::new(msgs),
                folded: Atom::new(folded),
                active: Atom::new(None),
                steers: Atom::new(Vec::new()),
                turn_counter: AtomicU64::new(0),
                model_calls: AtomicU32::new(0),
                last_input_tokens: AtomicU64::new(in_tok),
                last_est_tokens: AtomicU64::new(est_tok),
                last_request_unix_ms: AtomicU64::new(req_ms),
                pinned_template: Atom::new(tpl),
                last_announced_date: Atom::new(date),
                template_drift_checked: AtomicBool::new(drift_checked),
                google_round_seq: AtomicU64::new(round),
                deadline,
            }),
        }
    }
}

fn prompt_to_contents(prompt: &Prompt) -> Vec<PiContent> {
    let mut out = Vec::new();
    match &prompt.instruction {
        PromptInput::Text(text) if !text.is_empty() => {
            out.push(PiContent::Text { text: text.clone() });
        }
        PromptInput::Content(items) => {
            for item in items {
                match item {
                    UserInput::Text { text } if !text.is_empty() => {
                        out.push(PiContent::Text { text: text.clone() });
                    }
                    UserInput::Image { image_url, .. } => {
                        if let Some(img) = parse_data_image(image_url) {
                            out.push(img);
                        }
                    }
                    UserInput::File {
                        file_data,
                        filename,
                    } if !mutated(Mutation::PromptFileDropped) => {
                        out.push(PiContent::from_file_data(file_data, filename.as_deref()));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    finalize_contents(out)
}

#[derive(Clone, Copy)]
enum ToolRoute {
    Direct,
    ClaudeBash,
    ClaudeRead,
    ClaudeWrite,
    ClaudeEdit,
    CodexExecCommand,
}

fn tool_supports_parallel(rt: &ToolRuntime, route: ToolRoute, call: &PiToolCall) -> bool {
    if call.arguments.get(UNPARSED_TOOL_ARGUMENTS_KEY).is_some() {
        return true;
    }
    match route {
        ToolRoute::ClaudeRead => rt.supports_parallel_tool_calls("Read"),
        ToolRoute::Direct => rt.supports_parallel_tool_calls(&call.name),
        _ => false,
    }
}

fn tool_call_batches(
    calls: &[PiToolCall],
    routes: &HashMap<String, ToolRoute>,
    rt: &ToolRuntime,
) -> Vec<Range<usize>> {
    let par = |i: usize| {
        let r = routes
            .get(&calls[i].name)
            .copied()
            .unwrap_or(ToolRoute::Direct);
        tool_supports_parallel(rt, r, &calls[i])
    };
    let (mut batches, mut i) = (Vec::new(), 0);
    while i < calls.len() {
        let start = i;
        i += 1;
        if par(start) {
            while i < calls.len() && par(i) {
                i += 1;
            }
        }
        batches.push(start..i);
    }
    batches
}

fn pi_spec(name: &str) -> Option<PiToolSpec> {
    Some(PiToolSpec {
        name: name.to_owned(),
        description: nanocode_backend_pi_tools::description(name)?.to_owned(),
        parameters: nanocode_backend_pi_tools::parameters(name)?,
    })
}

fn collect_tool_specs(
    rt: &ToolRuntime,
    sid: &str,
) -> Result<(Vec<PiToolSpec>, HashMap<String, ToolRoute>)> {
    let (mut raw, mut names) = (Vec::new(), HashSet::new());
    for def in rt.try_model_specs(sid).map_err(req_err)? {
        let (name, desc, params) = match def {
            ToolDefinition::Function {
                name,
                description,
                parameters,
                ..
            } => (name, description, parameters),
            ToolDefinition::ToolSearch {
                description,
                parameters,
                ..
            } => ("tool_search".into(), description, parameters),
            _ => continue,
        };
        if name.as_ref() == "hands" {
            continue;
        }
        let parameters = serde_json::to_value(&params)
            .unwrap_or_else(|_| json!({ "type": "object", "properties": {} }));
        names.insert(name.to_string());
        raw.push(PiToolSpec {
            name: name.into(),
            description: desc.to_string(),
            parameters,
        });
    }

    let (mut specs, mut routes, mut hidden) = (Vec::new(), HashMap::new(), HashSet::new());
    let has_native = HAND_TOOLS.iter().any(|&n| names.contains(n));
    if has_native {
        hidden.extend(["Bash", "Read", "Edit", "Write", "exec_command"]);
    } else {
        for (pi, hand, route) in [
            ("read", "Read", ToolRoute::ClaudeRead),
            ("bash", "Bash", ToolRoute::ClaudeBash),
            ("edit", "Edit", ToolRoute::ClaudeEdit),
            ("write", "Write", ToolRoute::ClaudeWrite),
        ] {
            if names.contains(hand)
                && let Some(s) = pi_spec(pi)
            {
                specs.push(s);
                routes.insert(pi.to_owned(), route);
                hidden.insert(hand);
            } else if pi == "bash"
                && names.contains("exec_command")
                && let Some(s) = pi_spec("bash")
            {
                specs.push(s);
                routes.insert("bash".to_owned(), ToolRoute::CodexExecCommand);
                hidden.insert("exec_command");
            }
        }
        if routes.contains_key("bash") {
            hidden.insert("exec_command");
        }
    }

    let (mut native, mut extra) = (Vec::new(), Vec::new());
    let shuffled = mutated(Mutation::ToolOrderShuffled);
    for s in raw {
        if hidden.contains(s.name.as_str()) || routes.contains_key(&s.name) {
            continue;
        }
        routes.insert(s.name.clone(), ToolRoute::Direct);
        if shuffled {
            specs.push(s);
        } else if has_native && HAND_TOOLS.contains(&s.name.as_str()) {
            native.push(s);
        } else {
            extra.push(s);
        }
    }
    if !shuffled {
        native.sort_by_key(|s| {
            HAND_TOOLS
                .iter()
                .position(|&n| n == s.name)
                .unwrap_or(usize::MAX)
        });
        extra.sort_by(|a, b| a.name.cmp(&b.name));
        specs.extend(native);
        specs.extend(extra);
    }
    Ok((specs, routes))
}

async fn run_one_tool(
    rt: &ToolRuntime,
    target: &str,
    args: &Value,
    ctx: ToolContext<'_>,
) -> std::result::Result<(Vec<PiContent>, bool), String> {
    let raw = serde_json::value::to_raw_value(args).unwrap_or_else(|_| {
        RawValue::from_string("{}".to_owned()).unwrap_or_else(|_| unreachable!())
    });
    match rt.execute_tool(target, ToolInput::Function(raw), ctx).await {
        Ok(out) => Ok(tool_output_to_pi_content(&out)),
        Err(e) => Ok((
            vec![PiContent::Text {
                text: e.to_string(),
            }],
            true,
        )),
    }
}

async fn execute_routed_tool(
    rt: &ToolRuntime,
    route: ToolRoute,
    name: &str,
    args: &Value,
    ctx: ToolContext<'_>,
) -> std::result::Result<(Vec<PiContent>, bool), String> {
    let put = |m: &mut Map<String, Value>, src: &str, dst: &str| {
        if let Some(v) = args.get(src).and_then(Value::as_str) {
            m.insert(dst.to_owned(), Value::String(v.to_owned()));
        }
    };
    match route {
        ToolRoute::Direct => run_one_tool(rt, name, args, ctx).await,
        ToolRoute::ClaudeBash | ToolRoute::CodexExecCommand => {
            let (target, cmd, tkey, max_ms) = match route {
                ToolRoute::ClaudeBash => ("Bash", "command", "timeout", 600_000.0),
                _ => ("exec_command", "cmd", "yield_time_ms", 30_000.0),
            };
            let mut m = Map::new();
            put(&mut m, "command", cmd);
            if let Some(s) = args.get("timeout").and_then(Value::as_f64)
                && s.is_finite()
                && s > 0.0
            {
                m.insert(
                    tkey.to_owned(),
                    Value::Number(((s * 1000.0).clamp(1000.0, max_ms) as u64).into()),
                );
            }
            run_one_tool(rt, target, &Value::Object(m), ctx).await
        }
        ToolRoute::ClaudeRead => {
            let mut m = Map::new();
            put(&mut m, "path", "file_path");
            for k in ["offset", "limit"] {
                if let Some(v) = args.get(k) {
                    m.insert(k.to_owned(), v.clone());
                }
            }
            run_one_tool(rt, "Read", &Value::Object(m), ctx).await
        }
        ToolRoute::ClaudeWrite => {
            let mut m = Map::new();
            put(&mut m, "path", "file_path");
            put(&mut m, "content", "content");
            run_one_tool(rt, "Write", &Value::Object(m), ctx).await
        }
        ToolRoute::ClaudeEdit => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or_default();
            let get = |o: &Value, a: &str, b: &str| {
                o.get(a)
                    .or_else(|| o.get(b))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            let pairs: Vec<(String, String)> =
                if let Some(edits) = args.get("edits").and_then(Value::as_array) {
                    edits
                        .iter()
                        .map(|e| {
                            (
                                get(e, "oldText", "old_string"),
                                get(e, "newText", "new_string"),
                            )
                        })
                        .collect()
                } else if args
                    .get("oldText")
                    .or_else(|| args.get("old_string"))
                    .and_then(Value::as_str)
                    .is_some()
                {
                    vec![(
                        get(args, "oldText", "old_string"),
                        get(args, "newText", "new_string"),
                    )]
                } else {
                    Vec::new()
                };
            if pairs.is_empty() {
                return Ok((
                    vec![PiContent::Text {
                        text: "edit requires non-empty edits array".to_owned(),
                    }],
                    true,
                ));
            }
            let mut combined = Vec::new();
            for (old_s, new_s) in pairs {
                let body = json!({ "file_path": path, "old_string": old_s, "new_string": new_s });
                let (c, is_err) = run_one_tool(rt, "Edit", &body, ctx).await?;
                combined.extend(c);
                if is_err {
                    return Ok((combined, true));
                }
            }
            Ok((combined, false))
        }
    }
}

fn pi_result_text(content: &[PiContent]) -> String {
    let mut out = String::new();
    for b in content {
        let PiContent::Text { text } = b else {
            continue;
        };
        if !out.is_empty() && !out.ends_with('\n') && !text.starts_with('\n') {
            out.push('\n');
        }
        let rem = MAX_EVENT_RESULT_BYTES.saturating_sub(out.len());
        if rem == 0 {
            break;
        }
        if text.len() <= rem {
            out.push_str(text);
        } else {
            out.push_str(&text[..text.floor_char_boundary(rem)]);
            break;
        }
    }
    out
}

fn emit(events: &AgentEventPublisher, kind: AgentEventKind, payload: Value) {
    if let Ok(enc) = EventPayload::encode(&payload) {
        let _ = events.publish_next(kind, enc);
    }
}

fn emit_failed(
    events: &AgentEventPublisher,
    model: &str,
    transport: &str,
    err: &NanocodeError,
    dur: u64,
) {
    emit(
        events,
        AgentEventKind::RunError,
        json!({ "message": err.to_string() }),
    );
    let status = match err {
        NanocodeError::TurnCancelled | NanocodeError::TurnStopped => "cancelled",
        _ => "failed",
    };
    emit(
        events,
        AgentEventKind::RunFailed,
        json!({
            "failure": run_failure(err),
            "status": status,
            "model": model,
            "transport": transport,
            "orchestration": FAMILY,
            "duration_ns": dur,
        }),
    );
}

fn make_model_out(
    turn: String,
    response: Box<RawValue>,
    duration_ns: Option<u64>,
) -> ModelOut<Box<RawValue>> {
    ModelOut {
        turn,
        response,
        content: None,
        duration_ns,
        attempt: None,
        time_to_first_event_ns: None,
        time_to_first_output_ns: None,
        replayed: false,
    }
}

struct ModelCall<'a> {
    model: &'a str,
    system: &'a str,
    msgs: &'a [PiMessage],
    specs: &'a [PiToolSpec],
    thinking: Thinking,
    sid_override: Option<&'a str>,
    retention: CacheRetention,
    events: &'a AgentEventPublisher,
}

impl Inner {
    fn life(&self) -> u8 {
        self.life.load(Ordering::Acquire)
    }

    fn model_name(&self) -> &str {
        self.config.model.as_str()
    }

    fn provider_kind(&self) -> ProviderKind {
        ProviderKind::for_model(self.model_name())
    }

    fn thinking(&self) -> Thinking {
        *self.thinking.get()
    }

    fn session_ctx(&self) -> AgentSessionContext {
        AgentSessionContext::from_backend(
            self.config.workspace.to_string_lossy().into_owned(),
            Vec::new(),
        )
    }

    fn steer_accepted(
        &self,
        events: &AgentEventPublisher,
        turn_id: &str,
        idx: u64,
        id: Option<&str>,
        steer: &Prompt,
    ) {
        let item = id.map_or_else(|| idx.to_string(), str::to_owned);
        emit(
            events,
            AgentEventKind::InputAccepted,
            json!({
                "session_id": self.config.session_id,
                "turn_id": turn_id,
                "item_id": format!("{turn_id}:steer:{item}"),
                "kind": "steer",
                "request_id": id,
                "input": steer.instruction,
            }),
        );
        emit(
            events,
            AgentEventKind::RunSteered,
            json!({ "steer_index": idx, "message_id": id }),
        );
    }

    fn build_checkpoint_payload(&self) -> PiCheckpointPayload {
        let mut p = PiCheckpointPayload::new(
            self.model_name().to_owned(),
            self.thinking(),
            (*self.messages.get()).clone(),
        );
        p.template = (*self.pinned_template.get()).clone();
        p.cache_one_hour = self.config.cache_retention == CacheRetention::Long;
        p.cache_retention = Some(self.config.cache_retention);
        p.last_request_unix_ms = self.last_request_unix_ms.load(Ordering::Acquire);
        p.last_input_tokens = self.last_input_tokens.load(Ordering::Acquire);
        p.last_est_tokens = self.last_est_tokens.load(Ordering::Acquire);
        p
    }

    fn checkpoint(&self) -> SessionCheckpoint {
        let c = &self.config;
        SessionCheckpoint::native(
            c.session_id.clone(),
            c.model.clone(),
            self.thinking(),
            c.lineage.clone(),
            c.session_id.clone(),
            None,
            true,
            self.build_checkpoint_payload().to_value(),
        )
    }

    fn system_prompt(&self, specs: &[PiToolSpec]) -> String {
        let extra_tools = specs
            .iter()
            .filter(|s| nanocode_backend_pi_tools::prompt_snippet(&s.name).is_none())
            .map(|s| crate::prompts::ExtraToolPrompt {
                name: s.name.clone(),
                snippet: s
                    .description
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_owned(),
                guidelines: Vec::new(),
            })
            .collect();
        build_system_prompt(&SystemPromptOptions {
            cwd: self.config.workspace.to_string_lossy().into_owned(),
            selected_tools: specs.iter().map(|s| s.name.clone()).collect(),
            extra_tools,
            append_system_prompt: self.config.append_system_prompt.clone(),
            context_files: self.config.context_files.clone(),
            custom_prompt: None,
        })
    }

    async fn record_cache_state(&self, retention: CacheRetention) {
        if retention == CacheRetention::None {
            return;
        }
        let now = nanocode_platform::unix_millis();
        self.last_request_unix_ms.store(now, Ordering::Release);
        self.decide(PiDecision::CacheState {
            cache_one_hour: retention == CacheRetention::Long,
            cache_retention: Some(retention),
            last_request_unix_ms: now,
        })
        .await;
    }

    async fn call_model(&self, m: ModelCall<'_>) -> Result<PiModelResponse> {
        let c = &self.config;
        let idx = self.model_calls.fetch_add(1, Ordering::AcqRel);
        let max_tok = c
            .max_output_tokens
            .unwrap_or_else(|| default_max_output_tokens(m.model));
        fn pick_sender<'a>(
            opt: Option<&'a Arc<dyn Sender>>,
            fallback: Option<&'a Arc<dyn Sender>>,
            who: &str,
        ) -> Result<&'a dyn Sender> {
            opt.or(fallback).map(Arc::as_ref).ok_or_else(|| {
                req_err(format!(
                    "Pi backend requires an HTTP sender for {who} models"
                ))
            })
        }
        let sender = |opt, who| pick_sender(opt, c.sender.as_ref(), who);
        match ProviderKind::for_model(m.model) {
            ProviderKind::Anthropic => {
                let s = sender(c.anthropic_sender.as_ref(), "Anthropic")?;
                let ep = c.anthropic.as_ref().ok_or_else(|| {
                    req_err("Pi backend requires an Anthropic endpoint for Claude models (set ANTHROPIC_API_KEY or configure providers.claude)")
                })?;
                let opts = anthropic::AnthropicRequestOptions {
                    headless: c.headless,
                    cache_retention: m.retention,
                };
                let build = if m.retention == CacheRetention::None {
                    anthropic::build_request_uncached
                } else {
                    anthropic::build_request_with_options
                };
                let req = build(
                    m.model,
                    m.system,
                    m.msgs,
                    m.specs,
                    m.thinking,
                    max_tok,
                    ep.subscription,
                    opts,
                );
                let res = anthropic::run_stream_call(s, ep, &req, m.specs, idx, m.events).await;
                self.record_cache_state(m.retention).await;
                res
            }
            ProviderKind::OpenAi => {
                let s = sender(None, "OpenAI")?;
                let ep = c.openai.as_ref().ok_or_else(|| {
                    req_err("Pi backend requires an OpenAI endpoint for GPT models (set OPENAI_API_KEY or configure providers.codex)")
                })?;
                let sid = if m.retention == CacheRetention::None {
                    ""
                } else {
                    m.sid_override.unwrap_or(&c.session_id)
                };
                let opts = openai::OpenAiRequestOptions {
                    model: m.model,
                    session_id: sid,
                    thinking: m.thinking,
                    max_output_tokens: Some(max_tok),
                };
                let body = openai::build_request_body_with_retention(
                    ep,
                    opts,
                    m.system,
                    m.msgs,
                    m.specs,
                    m.retention,
                );
                let res = openai::run_stream_call(s, ep, sid, &body, idx, m.events).await;
                self.record_cache_state(m.retention).await;
                res
            }
            ProviderKind::Google => {
                let s = sender(c.google_sender.as_ref(), "Google")?;
                let ep = c.google.as_ref().ok_or_else(|| {
                    req_err("Pi backend requires a Google endpoint for Gemini models (set GEMINI_API_KEY or configure google)")
                })?;
                let opts = google::GoogleRequestOptions {
                    model: m.model,
                    thinking: m.thinking,
                    max_output_tokens: max_tok,
                };
                let mut body = google::build_request_body(opts, m.system, m.msgs, m.specs);
                google::attach_session_id(&mut body, ep, &c.session_id);
                let seq = usize::try_from(self.google_round_seq.fetch_add(1, Ordering::AcqRel))
                    .unwrap_or(0);
                let round = seq.max(m.msgs.len()) + 1;
                google::run_stream_round_call(s, ep, m.model, &body, round, idx, m.events).await
            }
        }
    }

    async fn generate_title(
        &self,
        content: String,
        model: ModelSelection,
    ) -> Result<Option<String>> {
        let Some(input) = nanocode_agent_core::title::input(&content) else {
            return Ok(None);
        };
        let (rt, _ev) = BackendRuntime::new(self.config.session_id.clone());
        let resp = self
            .call_model(ModelCall {
                model: &model.model,
                system: nanocode_agent_core::title::INSTRUCTIONS,
                msgs: &[PiMessage::user_text(input)],
                specs: &[],
                thinking: Thinking::Low,
                sid_override: None,
                retention: CacheRetention::None,
                events: &rt.events(),
            })
            .await?;
        Ok(nanocode_agent_core::title::parse(&resp.text()))
    }

    async fn compact_messages(
        &self,
        msgs: &mut Vec<PiMessage>,
        turn_ev: Option<&AgentEventPublisher>,
        usage: &mut PiUsage,
        instructions: Option<&str>,
    ) -> Result<()> {
        let Some(plan) = plan_compaction_split(msgs, DEFAULT_KEEP_RECENT_TOKENS) else {
            return Ok(());
        };
        let (quiet, _) = AgentEventPublisher::channel(self.config.session_id.clone());
        let ev = if mutated(Mutation::CompactionOutputPublished) {
            turn_ev.unwrap_or(&quiet)
        } else {
            &quiet
        };
        let split = plan.split_idx;
        let hist = &msgs[plan.history_start..plan.turn_start_idx.unwrap_or(split)];
        let prefix = plan.turn_start_idx.map_or(&[][..], |s| &msgs[s..split]);
        let wrap = |mut p: String| {
            if let Some(t) = instructions {
                p.push_str("\n\n## Compact Instructions\n");
                p.push_str(t);
            }
            PiMessage::user_text(p)
        };
        let is_split = plan.turn_start_idx.is_some();
        let hist_text = if is_split && hist.is_empty() {
            plan.previous_summary
                .clone()
                .unwrap_or_else(|| "No prior history.".to_owned())
        } else {
            let p = build_compaction_prompt(
                &serialize_messages_for_summary(hist),
                plan.previous_summary.as_deref(),
            );
            self.summarize(wrap(p), "Summarization", ev, usage).await?
        };
        let body = if is_split {
            let p = build_turn_prefix_prompt(&serialize_messages_for_summary(prefix));
            let pref = self
                .summarize(wrap(p), "Turn prefix summarization", ev, usage)
                .await?;
            format!("{hist_text}\n\n---\n\n**Turn Context (split turn):**\n\n{pref}")
        } else {
            hist_text
        };
        let ops = extract_file_ops(&[hist, prefix].concat(), plan.previous_summary.as_deref());
        let summary = format!("{body}{}", format_file_ops_xml(&ops));
        let mut compacted = Vec::with_capacity(msgs.len() - split + 1);
        compacted.push(PiMessage::user_text(format!(
            "The conversation history before this point was compacted into the following summary:\n\n<summary>\n{summary}\n</summary>"
        )));
        compacted.extend_from_slice(&msgs[split..]);
        *msgs = compacted;
        Ok(())
    }

    async fn summarize(
        &self,
        prompt: PiMessage,
        label: &str,
        events: &AgentEventPublisher,
        usage: &mut PiUsage,
    ) -> Result<String> {
        let resp = self
            .call_model(ModelCall {
                model: self.model_name(),
                system: SUMMARIZATION_SYSTEM_PROMPT,
                msgs: &[prompt],
                specs: &[],
                thinking: Thinking::Low,
                sid_override: None,
                retention: CacheRetention::None,
                events,
            })
            .await?;
        if !mutated(Mutation::CompactionUsageDropped) {
            usage.accumulate(&resp.usage);
        }
        validate_compaction_response(&resp, label)
    }

    async fn persist_checkpoint(&self) -> Result<()> {
        let Some(durable) = &self.config.durable else {
            return Ok(());
        };
        let enc = EncodedPayload::encode(&self.build_checkpoint_payload().to_value())
            .map_err(agent_error)?;
        durable.commit_checkpoint(enc).await.map_err(agent_error)
    }

    async fn commit_fact(&self, fact: OwnedFact<PiDecision>) -> Option<u64> {
        let log = self.config.fact_log.as_ref()?;
        let cur = self.folded.update(Option::take).unwrap_or_default();
        let res = match commit_fact(log.as_ref(), cur, fact.clone()).await {
            Err(StoreError::NotCommitted(_)) => {
                let refolded = fold_facts::<PiFold>(log.as_ref()).await.ok()?;
                commit_fact(log.as_ref(), refolded, fact).await
            }
            other => other,
        };
        let (updated, seq) = res.ok()?;
        self.folded.set(Some(updated));
        Some(seq)
    }

    async fn decide(&self, decision: PiDecision) -> Option<u64> {
        self.commit_fact(Fact::Decision(Decision::Backend(decision)))
            .await
    }

    async fn commit_standalone(&self, decision: PiDecision) {
        if self.busy.load(Ordering::Acquire) {
            self.decide(decision).await;
            return;
        }
        let null = || RawValue::from_string("null".to_owned()).ok();
        let (Some(value), Some(metadata), Some(result)) = (null(), null(), null()) else {
            return;
        };
        let turn = format!("idle-{}", nanocode_platform::uuid_v7());
        self.commit_fact(Fact::Input(Input {
            turn: turn.clone(),
            kind: InputKind::Harness,
            value,
            metadata,
            hand: None,
            first: None,
            session_id: None,
            item_id: None,
        }))
        .await;
        let Some(last) = self.decide(decision).await else {
            return;
        };
        self.commit_fact(Fact::Marker(Marker::Status {
            turn,
            status: TurnStatus::Finished {
                last,
                outcome: Outcome::Completed,
                result,
                cost_usd: None,
            },
        }))
        .await;
    }

    async fn commit_compaction(&self, turn: &str, active_turn: Option<String>, msgs: &[PiMessage]) {
        if self.config.fact_log.is_none() {
            return;
        }
        if !self
            .folded
            .read(|o| o.as_ref().is_some_and(|f| f.state().has_template()))
        {
            let pinned = (*self.pinned_template.get()).clone().unwrap_or_default();
            self.decide(PiDecision::Template(pinned)).await;
        }
        let Ok(raw) = serde_json::value::to_raw_value(&PiCompacted {
            messages: msgs.to_vec(),
        }) else {
            return;
        };
        self.decide(PiDecision::Compacting { active_turn }).await;
        self.commit_fact(Fact::ModelOut(make_model_out(turn.to_owned(), raw, None)))
            .await;
    }

    async fn refold_for_turn(
        &self,
        req_id: Option<&str>,
    ) -> (bool, Vec<PiToolCall>, Option<String>) {
        let Some(log) = self.config.fact_log.as_ref() else {
            return (false, Vec::new(), None);
        };
        if let Ok(folded) = fold_facts::<PiFold>(log.as_ref()).await {
            self.folded.set(Some(folded));
        }
        self.folded.read(|opt| {
            let Some(st) = opt.as_ref().map(Folded::state) else {
                return (false, Vec::new(), None);
            };
            if !st.messages.is_empty() {
                self.messages.set(st.messages.clone());
            }
            if req_id.is_some() && st.active_turn.as_deref() == req_id {
                let pending = st.pending_tool_calls();
                let tail = pending
                    .is_empty()
                    .then(|| st.completed_tail_text())
                    .flatten();
                return (true, pending, tail);
            }
            (false, Vec::new(), None)
        })
    }

    async fn run_tool_call(
        &self,
        call: &PiToolCall,
        route: ToolRoute,
        turn_id: &str,
        cancel: &Signal,
    ) -> Option<(Vec<PiContent>, bool, u64)> {
        let started = nanocode_platform::now();
        let outcome = if let Some(unparsed) = call.arguments.get(UNPARSED_TOOL_ARGUMENTS_KEY) {
            let msg = unparsed
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("invalid JSON arguments");
            Some((
                vec![PiContent::Text {
                    text: format!(
                        "Malformed JSON arguments for tool '{}': {msg}. Retry with valid JSON object arguments.",
                        call.name
                    ),
                }],
                true,
            ))
        } else {
            let c = &self.config;
            let ctx = ToolContext::new(self.model_name(), &c.session_id, &call.id, &[], 0)
                .with_turn_id(Some(turn_id))
                .with_root_session_id(Some(&c.lineage.root_session_id));
            let fut = execute_routed_tool(&c.runtime, route, &call.name, &call.arguments, ctx);
            match select(Box::pin(fut), Box::pin(cancel.wait())).await {
                Either::Left((Ok(r), _)) => Some(r),
                Either::Left((Err(e), _)) => Some((vec![PiContent::Text { text: e }], true)),
                Either::Right(((), _)) => None,
            }
        };
        outcome.map(|(c, err)| (c, err, elapsed_ns(started)))
    }

    fn cancel_turn(&self, key: Option<u64>) {
        if let Some(a) = (*self.active.get()).as_ref()
            && key.is_none_or(|k| a.key == k)
        {
            a.cancel.fire();
        }
    }

    fn enqueue_steer(&self, key: BackendTurnKey, id: Option<String>, prompt: Prompt) -> Result<()> {
        if !(*self.active.get())
            .as_ref()
            .is_some_and(|a| a.key == key.0 && !a.cancel.is_fired())
        {
            return Err(NanocodeError::TurnNotSteerable);
        }
        let mut list = (*self.steers.get()).clone();
        list.push(PendingSteer { id, prompt });
        self.steers.set(list);
        Ok(())
    }

    fn start_turn(self: Arc<Self>, prompt: BackendPrompt) -> Result<BackendTurn> {
        if self.life() != OPEN {
            return Err(NanocodeError::AgentStopped);
        }
        if prompt.cancel_on_admission && mutated(Mutation::CancelAdmissionCorruptsState) {
            return Ok(BackendTurn {
                request_id: prompt.request_id,
                result: Box::pin(async { Err(NanocodeError::TurnCancelled) }),
            });
        }
        if self
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            if prompt.cancel_on_admission {
                let (ev, model, tr) = (
                    prompt.events,
                    self.model_name().to_owned(),
                    self.provider_kind().transport_label(),
                );
                return Ok(BackendTurn {
                    request_id: prompt.request_id,
                    result: Box::pin(async move {
                        emit_failed(&ev, &model, tr, &NanocodeError::TurnCancelled, 0);
                        Err(NanocodeError::TurnCancelled)
                    }),
                });
            }
            return Err(req_err("another Pi turn is already running"));
        }
        let cancel = Arc::new(Signal::new());
        if prompt.cancel_on_admission {
            cancel.fire();
        }
        self.active.set(Some(ActiveTurn {
            key: prompt.key.0,
            cancel: Arc::clone(&cancel),
        }));
        let request_id = prompt.request_id.clone();
        Ok(BackendTurn {
            request_id,
            result: Box::pin(async move { self.run_turn(prompt, cancel).await }),
        })
    }

    async fn run_turn(
        self: Arc<Self>,
        prompt: BackendPrompt,
        cancel: Arc<Signal>,
    ) -> Result<TurnResult> {
        let turn_num = self.turn_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let turn_id = format!("pi-turn-{turn_num}");
        self.model_calls.store(0, Ordering::Release);
        let started = nanocode_platform::now();
        let events = prompt.events.clone();
        let provider = self.provider_kind();
        let req_id = prompt.request_id.clone().unwrap_or_default();
        let (resuming, pending_calls, completed_text) =
            self.refold_for_turn(prompt.request_id.as_deref()).await;

        let mut turn = Turn {
            inner: &self,
            events: events.clone(),
            cancel: Arc::clone(&cancel),
            turn_id: turn_id.clone(),
            req_id: req_id.clone(),
            provider,
            msgs: (*self.messages.get()).clone(),
            usage: PiUsage::default(),
            last_in: self.last_input_tokens.load(Ordering::Acquire),
            last_est: self.last_est_tokens.load(Ordering::Acquire),
            routes: HashMap::new(),
        };

        if turn.cancelled() {
            if resuming && self.life() == OPEN {
                if !pending_calls.is_empty() {
                    turn.close_cancelled(&pending_calls, true).await;
                }
                self.decide(PiDecision::TurnFinished { request_id: req_id })
                    .await;
                self.messages.set(turn.msgs);
                let _ = self.persist_checkpoint().await;
            }
            self.active.set(None);
            self.busy.store(false, Ordering::Release);
            emit_failed(
                &events,
                self.model_name(),
                provider.transport_label(),
                &NanocodeError::TurnCancelled,
                elapsed_ns(started),
            );
            return Err(NanocodeError::TurnCancelled);
        }

        let acc_tid = events.turn_id().unwrap_or(events.request_id()).to_owned();
        let mut steer_idx = 0u64;
        if !resuming {
            emit(
                &events,
                AgentEventKind::InputAccepted,
                json!({
                    "session_id": self.config.session_id,
                    "turn_id": acc_tid,
                    "item_id": format!("{acc_tid}:prompt"),
                    "kind": "prompt",
                    "request_id": prompt.request_id,
                    "input": prompt.prompt.instruction,
                }),
            );
            for (id, s) in &prompt.carried_steers {
                self.steer_accepted(&events, &acc_tid, steer_idx, Some(id), s);
                steer_idx += 1;
            }
        }
        emit(
            &events,
            AgentEventKind::RunStarted,
            run_started_payload(self.model_name(), provider, self.thinking()),
        );
        if !resuming {
            let p_content = prompt_to_contents(&prompt.prompt);
            let s_contents: Vec<Vec<PiContent>> = prompt
                .carried_steers
                .iter()
                .map(|(_, p)| prompt_to_contents(p))
                .collect();
            turn.msgs.push(PiMessage::User {
                content: p_content.clone(),
            });
            for c in &s_contents {
                turn.msgs.push(PiMessage::User { content: c.clone() });
            }
            self.messages.set(turn.msgs.clone());
            self.decide(PiDecision::TurnStarted {
                request_id: req_id.clone(),
                prompt: p_content,
                steers: s_contents,
            })
            .await;
        }

        let ctx_win = (*self.auto_compact.get())
            .or(self.config.context_window)
            .unwrap_or_else(|| default_context_window(self.model_name()));
        let (mut empty_done, mut inc_done) = (false, false);
        let mut final_message = String::new();
        let mut outcome: Result<TurnResult> = Err(req_err(format!(
            "Pi turn reached maximum tool rounds ({MAX_ROUNDS}) without completing"
        )));
        let (mut continuations, mut overflows) = (0u32, 0u32);
        let (mut last_err, mut err_streak): (Option<String>, usize) = (None, 0);

        if resuming && let Some(text) = completed_text {
            final_message = text;
            outcome = Ok(TurnResult {
                request_id: prompt.request_id.clone(),
                turn_id: Some(turn_id.clone()),
                final_message: final_message.clone(),
                usage: Some(turn.usage.to_turn_usage(None)),
                boundary: None,
            });
            self.decide(PiDecision::TurnFinished {
                request_id: req_id.clone(),
            })
            .await;
        }

        let mut preflight_err = None;
        let mut preflight_failed = false;
        if outcome.is_err() {
            match collect_tool_specs(&self.config.runtime, &self.config.session_id) {
                Ok((_, r)) => turn.routes = r,
                Err(e) => preflight_err = Some(e),
            }
        }
        if resuming && !pending_calls.is_empty() {
            if let Some(e) = preflight_err.take() {
                outcome = Err(e);
                preflight_failed = true;
            } else if turn.run_resumed(&pending_calls).await {
                outcome = Err(NanocodeError::TurnCancelled);
            }
        }

        let skip = preflight_failed
            || outcome.is_ok()
            || matches!(outcome, Err(NanocodeError::TurnCancelled));
        for _ in 0..if skip { 0 } else { MAX_ROUNDS } {
            if turn.cancelled() {
                outcome = Err(NanocodeError::TurnCancelled);
                break;
            }
            let (live_specs, routes) = match preflight_err.take().map_or_else(
                || collect_tool_specs(&self.config.runtime, &self.config.session_id),
                Err,
            ) {
                Ok(v) => v,
                Err(e) => {
                    outcome = Err(e);
                    break;
                }
            };
            turn.routes = routes;
            let (system, specs, cache_key) = turn.resolve_template(live_specs).await;

            for steer in (*self.steers.set(Vec::new())).clone() {
                self.steer_accepted(
                    &events,
                    &acc_tid,
                    steer_idx,
                    steer.id.as_deref(),
                    &steer.prompt,
                );
                steer_idx += 1;
                let content = prompt_to_contents(&steer.prompt);
                turn.msgs.push(PiMessage::User {
                    content: content.clone(),
                });
                self.decide(PiDecision::UserMessage { content }).await;
            }
            if let Some(rem) = &self.deadline
                && let Some(notice) = rem.notice()
            {
                let text = format!("<system-reminder>\n{notice}\n</system-reminder>");
                emit(
                    &events,
                    AgentEventKind::ContextNotice,
                    json!({ "role": "user", "text": &text }),
                );
                turn.push_user(text).await;
            }

            let est_now = estimate_model_messages_tokens(self.model_name(), &turn.msgs);
            let est_tok = calibrated_tokens(est_now, turn.last_in, turn.last_est);
            if ctx_win > DEFAULT_RESERVE_TOKENS
                && est_tok > ctx_win.saturating_sub(DEFAULT_RESERVE_TOKENS)
            {
                turn.compact(est_now).await;
            }

            let m_started = nanocode_platform::now();
            let call = ModelCall {
                model: self.model_name(),
                system: &system,
                msgs: &turn.msgs,
                specs: &specs,
                thinking: self.thinking(),
                sid_override: cache_key.as_deref(),
                retention: self.config.cache_retention,
                events: &events,
            };
            let res = match select(Box::pin(self.call_model(call)), Box::pin(cancel.wait())).await {
                Either::Left((r, _)) => r,
                Either::Right(((), _)) => Err(NanocodeError::TurnCancelled),
            };
            let mut resp = match res {
                Ok(r) => r,
                Err(e) => {
                    if is_context_exceeded(&e) && overflows < MAX_OVERFLOW_RECOVERIES {
                        overflows += 1;
                        let est = estimate_model_messages_tokens(self.model_name(), &turn.msgs);
                        if turn.compact(est).await {
                            continue;
                        }
                    }
                    outcome = Err(e);
                    break;
                }
            };
            let m_dur = elapsed_ns(m_started);
            resp.reported_model
                .get_or_insert_with(|| self.model_name().to_owned());
            resp.provider.get_or_insert(provider);
            turn.usage.accumulate(&resp.usage);

            let stop = resp.stop_reason.as_deref().map(str::to_ascii_lowercase);
            let tool_calls = resp.tool_calls();
            let text = resp.text();
            let visible = !text.trim().is_empty() || !tool_calls.is_empty();
            if stop.as_deref() == Some("refusal") {
                outcome = Err(req_err(if text.trim().is_empty() {
                    "Pi model refused the request".into()
                } else {
                    format!("Pi model refused the request: {}", text.trim())
                }));
                break;
            }

            let seq = match serde_json::value::to_raw_value(&resp) {
                Ok(raw) => {
                    self.commit_fact(Fact::ModelOut(make_model_out(
                        req_id.clone(),
                        raw,
                        Some(m_dur),
                    )))
                    .await
                }
                Err(_) => None,
            };
            let truncated = matches!(
                stop.as_deref(),
                Some("maxtokens" | "max_tokens" | "incomplete")
            );
            let keep_cut = truncated && has_preservable_reasoning(&resp.content, provider);
            if !resp.content.is_empty() && (visible || keep_cut) {
                turn.msgs.push(PiMessage::Assistant {
                    content: resp.content.clone(),
                    model: resp.reported_model.clone(),
                    provider: Some(provider),
                });
                self.messages.set(turn.msgs.clone());
                let _ = self.persist_checkpoint().await;
            }
            let reported = resp.usage.context_tokens();
            if reported > 0 {
                turn.last_in = reported;
                turn.last_est = estimate_model_messages_tokens(self.model_name(), &turn.msgs);
                self.last_input_tokens
                    .store(turn.last_in, Ordering::Release);
                self.last_est_tokens.store(turn.last_est, Ordering::Release);
            }

            if tool_calls.is_empty() {
                if matches!(stop.as_deref(), Some("pauseturn" | "pause_turn")) {
                    continue;
                }
                if truncated {
                    if continuations < MAX_CONTINUATIONS {
                        continuations += 1;
                        turn.push_user(CONTINUE_PROMPT.to_owned()).await;
                        continue;
                    }
                    outcome = Err(req_err(format!(
                        "Pi model output truncated before completion (stop_reason={})",
                        resp.stop_reason.as_deref().unwrap_or("unknown")
                    )));
                    break;
                }
                if !self.steers.get().is_empty() {
                    continue;
                }
                if let Some(nudge) = recovery_prompt(&text, &mut empty_done, &mut inc_done) {
                    turn.push_user(nudge.to_owned()).await;
                    continue;
                }
                if text.trim().is_empty() {
                    outcome = Err(req_err(
                        "Pi model returned an empty response with no tool calls",
                    ));
                    break;
                }
                final_message = text;
                outcome = Ok(TurnResult {
                    request_id: prompt.request_id.clone(),
                    turn_id: Some(turn_id.clone()),
                    final_message: final_message.clone(),
                    usage: Some(turn.usage.to_turn_usage(None)),
                    boundary: None,
                });
                break;
            }

            continuations = 0;
            let (cancelled_at, all_err, sig) = turn
                .run_batches(&tool_calls, &specs, seq, prompt.request_id.as_ref())
                .await;
            let _ = self.persist_checkpoint().await;
            if let Some(from) = cancelled_at {
                outcome = Err(NanocodeError::TurnCancelled);
                turn.close_cancelled(&tool_calls[from..], self.life() == OPEN)
                    .await;
                break;
            }
            if all_err && !sig.is_empty() {
                if last_err.as_deref() == Some(sig.as_str()) {
                    err_streak += 1;
                } else {
                    last_err = Some(sig);
                    err_streak = 1;
                }
                if err_streak >= MAX_IDENTICAL_ERRORS {
                    outcome = Err(req_err(format!(
                        "Pi aborted after {err_streak} consecutive identical tool errors: {}",
                        last_err.as_deref().unwrap_or_default()
                    )));
                    break;
                }
            } else {
                (last_err, err_streak) = (None, 0);
            }
        }

        if outcome.is_ok()
            || (matches!(outcome, Err(NanocodeError::TurnCancelled))
                && cancel.is_fired()
                && self.life() == OPEN)
        {
            self.decide(PiDecision::TurnFinished { request_id: req_id })
                .await;
        }
        self.messages.set(turn.msgs);
        let _ = self.persist_checkpoint().await;
        self.active.set(None);
        self.busy.store(false, Ordering::Release);

        let dur = elapsed_ns(started);
        match &outcome {
            Ok(_) => emit(
                &events,
                AgentEventKind::RunCompleted,
                json!({
                    "status": "completed",
                    "model": self.model_name(),
                    "transport": provider.transport_label(),
                    "orchestration": FAMILY,
                    "duration_ns": dur,
                    "final_message": final_message,
                }),
            ),
            Err(e) => emit_failed(
                &events,
                self.model_name(),
                provider.transport_label(),
                e,
                dur,
            ),
        }
        outcome
    }
}

struct Turn<'a> {
    inner: &'a Inner,
    events: AgentEventPublisher,
    cancel: Arc<Signal>,
    turn_id: String,
    req_id: String,
    provider: ProviderKind,
    msgs: Vec<PiMessage>,
    usage: PiUsage,
    last_in: u64,
    last_est: u64,
    routes: HashMap<String, ToolRoute>,
}

impl Turn<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.is_fired() || self.inner.life() != OPEN
    }

    async fn push_user(&mut self, text: String) {
        let content = vec![PiContent::Text { text }];
        self.msgs.push(PiMessage::User {
            content: content.clone(),
        });
        self.inner.messages.set(self.msgs.clone());
        self.inner.decide(PiDecision::UserMessage { content }).await;
    }

    async fn record_result(
        &mut self,
        call: &PiToolCall,
        content: Vec<PiContent>,
        is_error: bool,
        dur: u64,
        durable: bool,
    ) {
        if durable
            && let Ok(output) = serde_json::value::to_raw_value(&json!({
                "tool_name": call.name,
                "content": content,
                "is_error": is_error,
                "success": !is_error,
            }))
        {
            self.inner
                .commit_fact(Fact::EffectResult(EffectResult {
                    call_id: call.id.clone(),
                    output,
                    duration_ns: Some(dur),
                    status: Some(if is_error { "failed" } else { "completed" }.to_owned()),
                    tool: Some(call.name.clone()),
                    structured_result: None,
                }))
                .await;
        }
        self.msgs.push(PiMessage::ToolResult {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            content,
            is_error,
        });
    }

    async fn close_cancelled(&mut self, calls: &[PiToolCall], durable: bool) {
        let content = cancelled_content();
        for call in calls {
            self.record_result(call, content.clone(), true, 0, durable)
                .await;
        }
        self.inner.messages.set(self.msgs.clone());
    }

    async fn compact(&mut self, before_est: u64) -> bool {
        let ok = self
            .inner
            .compact_messages(&mut self.msgs, Some(&self.events), &mut self.usage, None)
            .await
            .is_ok();
        if !ok || estimate_model_messages_tokens(self.inner.model_name(), &self.msgs) >= before_est
        {
            return false;
        }
        (self.last_in, self.last_est) = (0, 0);
        self.inner.last_input_tokens.store(0, Ordering::Release);
        self.inner.last_est_tokens.store(0, Ordering::Release);
        self.inner.messages.set(self.msgs.clone());
        self.inner
            .commit_compaction(&self.req_id, Some(self.req_id.clone()), &self.msgs)
            .await;
        true
    }

    async fn resolve_template(
        &mut self,
        live: Vec<PiToolSpec>,
    ) -> (String, Vec<PiToolSpec>, Option<String>) {
        let today = utc_date_ymd(nanocode_platform::unix_millis());
        if mutated(Mutation::ResumeRebuildsPrefix) {
            return (self.inner.system_prompt(&live), live, None);
        }
        if let Some(pinned) = (*self.inner.pinned_template.get()).clone() {
            if !self
                .inner
                .template_drift_checked
                .swap(true, Ordering::AcqRel)
            {
                let live_prompt = self.inner.system_prompt(&live);
                if live_prompt != pinned.system_prompt {
                    let drift = template_drift_notice(&pinned.system_prompt, &live_prompt);
                    self.push_user(format!("<system-reminder>\n{drift}\n</system-reminder>"))
                        .await;
                }
            }
            let prev = (*self.inner.last_announced_date.get()).clone();
            if prev
                .as_deref()
                .or(pinned.date.as_deref())
                .is_some_and(|d| d != today)
            {
                self.inner.last_announced_date.set(Some(today.clone()));
                self.push_user(format!(
                    "<system-reminder>\nCurrent UTC date is now {today}.\n</system-reminder>"
                ))
                .await;
            }
            return (pinned.system_prompt, pinned.tools, pinned.prompt_cache_key);
        }
        let prompt = self.inner.system_prompt(&live);
        let sid = self.inner.config.session_id.clone();
        let pinned = PiPinnedTemplate {
            system_prompt: prompt.clone(),
            tools: live.clone(),
            provider: Some(self.provider),
            prompt_cache_key: Some(sid.clone()),
            date: Some(today.clone()),
        };
        self.inner.pinned_template.set(Some(pinned.clone()));
        self.inner.last_announced_date.set(Some(today));
        self.inner
            .template_drift_checked
            .store(true, Ordering::Release);
        self.inner.decide(PiDecision::Template(pinned)).await;
        (prompt, live, Some(sid))
    }

    fn emit_call(&self, call: &PiToolCall) {
        emit(
            &self.events,
            AgentEventKind::ToolCall,
            json!({ "call_id": call.id, "tool": call.name, "arguments": call.arguments }),
        );
    }

    fn emit_result(&self, call: &PiToolCall, content: &[PiContent], is_error: bool, dur: u64) {
        emit(
            &self.events,
            AgentEventKind::ToolResult,
            json!({
                "call_id": call.id,
                "tool": call.name,
                "status": if is_error { "failed" } else { "completed" },
                "duration_ns": dur,
                "result": pi_result_text(content),
            }),
        );
    }

    async fn run_resumed(&mut self, calls: &[PiToolCall]) -> bool {
        for (idx, call) in calls.iter().enumerate() {
            if self.cancelled() {
                self.close_cancelled(&calls[idx..], self.inner.life() == OPEN)
                    .await;
                return true;
            }
            self.emit_call(call);
            let route = self
                .routes
                .get(&call.name)
                .copied()
                .unwrap_or(ToolRoute::Direct);
            let Some((c, err, dur)) = self
                .inner
                .run_tool_call(call, route, &self.turn_id, &self.cancel)
                .await
            else {
                self.close_cancelled(&calls[idx..], self.inner.life() == OPEN)
                    .await;
                return true;
            };
            self.emit_result(call, &c, err, dur);
            self.record_result(call, c, err, dur, true).await;
            self.inner.messages.set(self.msgs.clone());
        }
        false
    }

    async fn run_batches(
        &mut self,
        calls: &[PiToolCall],
        specs: &[PiToolSpec],
        seq: Option<u64>,
        req_id: Option<&String>,
    ) -> (Option<usize>, bool, String) {
        let (mut all_err, mut sig, mut blk) = (true, String::new(), 0u32);
        for batch in tool_call_batches(calls, &self.routes, &self.inner.config.runtime) {
            if self.cancelled() {
                return (Some(batch.start), all_err, sig);
            }
            for i in batch.clone() {
                let call = &calls[i];
                if specs.iter().any(|s| s.name == call.name)
                    || HAND_TOOLS.contains(&call.name.as_str())
                {
                    if let Some(model_out) = seq {
                        self.inner
                            .commit_fact(Fact::Intent(Intent {
                                turn: req_id.cloned(),
                                call_id: call.id.clone(),
                                tool: call.name.clone(),
                                target: IntentTarget::ToolUse(BlockRef {
                                    model_out,
                                    block: blk,
                                }),
                                cell: false,
                            }))
                            .await;
                    }
                    blk = blk.saturating_add(1);
                }
                self.emit_call(call);
            }
            let results = join_in_order(batch.clone().map(|i| {
                let call = &calls[i];
                let route = self
                    .routes
                    .get(&call.name)
                    .copied()
                    .unwrap_or(ToolRoute::Direct);
                let (inner, cancel, tid) =
                    (self.inner, self.cancel.as_ref(), self.turn_id.as_str());
                async move { inner.run_tool_call(call, route, tid, cancel).await }
            }))
            .await;
            let mut batch_cancelled = false;
            for (i, res) in batch.clone().zip(results) {
                let call = &calls[i];
                let Some((c, err, dur)) = res else {
                    batch_cancelled = true;
                    self.record_result(
                        call,
                        cancelled_content(),
                        true,
                        0,
                        self.inner.life() == OPEN,
                    )
                    .await;
                    continue;
                };
                self.emit_result(call, &c, err, dur);
                if err {
                    let prev = c
                        .iter()
                        .find_map(|b| match b {
                            PiContent::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .unwrap_or_default();
                    let cut = prev.floor_char_boundary(prev.len().min(160));
                    if !sig.is_empty() {
                        sig.push('|');
                    }
                    sig.push_str(&format!("{}:{}", call.name, &prev[..cut]));
                } else {
                    all_err = false;
                }
                self.record_result(call, c, err, dur, true).await;
            }
            self.inner.messages.set(self.msgs.clone());
            if batch_cancelled {
                return (Some(batch.end), all_err, sig);
            }
        }
        (None, all_err, sig)
    }
}

fn spawned(turn: BackendTurn) -> BackendTurn {
    let BackendTurn { request_id, result } = turn;
    let (tx, rx) = nanocode_sync::oneshot::channel();
    nanocode_platform::spawn(async move {
        let _ = tx.send(result.await);
    });
    BackendTurn {
        request_id,
        result: Box::pin(async move { rx.await.unwrap_or(Err(NanocodeError::AgentStopped)) }),
    }
}

impl Driver {
    fn compact_configured(&self, instructions: Option<String>) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let mut msgs = (*inner.messages.get()).clone();
            inner
                .compact_messages(
                    &mut msgs,
                    None,
                    &mut PiUsage::default(),
                    instructions.as_deref(),
                )
                .await?;
            inner.messages.set(msgs.clone());
            inner.last_input_tokens.store(0, Ordering::Release);
            inner.last_est_tokens.store(0, Ordering::Release);
            inner.commit_compaction("", None, &msgs).await;
            inner.persist_checkpoint().await
        })
    }
}

impl LifecycleBackend for Driver {
    fn harness_family(&self) -> HarnessFamily {
        HarnessFamily::new(FAMILY)
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::NONE;
        caps.checkpoint = true;
        caps.compaction = true;
        caps.resume = self.inner.config.durable.is_some();
        caps.steering = true;
        caps.identified_steering = true;
        caps.developer_messages = true;
        caps.thinking = Mutability::BetweenTurns;
        caps
    }

    fn persistence(&self) -> Option<Persistence> {
        self.inner
            .config
            .durable
            .as_ref()
            .map(|_| Persistence::durable(self.inner.config.session_id.clone()))
    }

    fn submit(&self, prompt: BackendPrompt) -> BackendFuture<Result<BackendTurn>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.start_turn(prompt).map(spawned) })
    }

    fn route(&self, prompt: BackendPrompt) -> BackendFuture<Result<BackendPromptRoute>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            if inner.life() != OPEN {
                return Err(NanocodeError::AgentStopped);
            }
            if inner.busy.load(Ordering::Acquire)
                && (*inner.active.get())
                    .as_ref()
                    .is_some_and(|a| !a.cancel.is_fired())
            {
                let mut list = (*inner.steers.get()).clone();
                list.push(PendingSteer {
                    id: prompt.request_id,
                    prompt: prompt.prompt,
                });
                inner.steers.set(list);
                return Ok(BackendPromptRoute::Steered);
            }
            let begun = prompt.begun.clone();
            let turn = inner.start_turn(prompt)?;
            if let Some(begun) = begun {
                begun().await?;
            }
            Ok(BackendPromptRoute::Started(spawned(turn)))
        })
    }

    fn steer(&self, key: BackendTurnKey, prompt: Prompt) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.enqueue_steer(key, None, prompt) })
    }

    fn steer_with_id(
        &self,
        key: BackendTurnKey,
        id: String,
        prompt: Prompt,
    ) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.enqueue_steer(key, Some(id), prompt) })
    }

    fn withdraw_steer(&self, _key: BackendTurnKey, id: String) -> BackendFuture<Result<bool>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let mut list = (*inner.steers.get()).clone();
            let before = list.len();
            list.retain(|e| e.id.as_deref() != Some(id.as_str()));
            let removed = list.len() != before;
            inner.steers.set(list);
            Ok(removed)
        })
    }

    fn cancel(&self, key: BackendTurnKey) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner.cancel_turn(Some(key.0));
            Ok(())
        })
    }

    fn cancel_active(&self) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner.cancel_turn(None);
            Ok(())
        })
    }

    fn set_harness_model(&self, model: ModelSelection) -> BackendFuture<Result<()>> {
        let same = model == self.inner.config.model;
        Box::pin(async move {
            if same {
                Ok(())
            } else {
                Err(req_err(
                    "the model is fixed for this Pi session; start a new session to change models",
                ))
            }
        })
    }

    fn set_thinking(&self, thinking: Thinking) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner.thinking.set(thinking);
            inner
                .commit_standalone(PiDecision::Settings { thinking })
                .await;
            let _ = inner.persist_checkpoint().await;
            Ok(())
        })
    }

    fn set_fast_mode(&self, _: bool) -> BackendFuture<Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn set_auto_compact_token_limit(&self, limit: Option<u64>) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner.auto_compact.set(limit);
            Ok(())
        })
    }

    fn compact(&self) -> BackendFuture<Result<()>> {
        self.compact_configured(None)
    }

    fn compact_with(&self, instructions: String) -> BackendFuture<Result<()>> {
        self.compact_configured(Some(instructions))
    }

    fn generate_title_with_model(
        &self,
        content: String,
        model: ModelSelection,
    ) -> BackendFuture<Result<Option<String>>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.generate_title(content, model).await })
    }

    fn side_question(&self, _: String) -> BackendFuture<Result<SideAnswer>> {
        Box::pin(async {
            Err(NanocodeError::UnsupportedCapability {
                capability: "side_question",
            })
        })
    }

    fn transcript(&self) -> BackendFuture<Result<Vec<PromptMessage>>> {
        let msgs = (*self.inner.messages.get()).clone();
        Box::pin(async move { Ok(prompt_messages(&msgs)) })
    }

    fn append_developer_message(&self, text: String) -> BackendFuture<Result<AgentSessionContext>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let content = vec![PiContent::Text { text }];
            let mut msgs = (*inner.messages.get()).clone();
            msgs.push(PiMessage::User {
                content: content.clone(),
            });
            inner.messages.set(msgs);
            if !mutated(Mutation::ResumeDropsDeveloperMessage) {
                inner
                    .commit_standalone(PiDecision::UserMessage { content })
                    .await;
            }
            inner.persist_checkpoint().await?;
            Ok(inner.session_ctx())
        })
    }

    fn context(&self) -> BackendFuture<Result<AgentSessionContext>> {
        let ctx = self.inner.session_ctx();
        Box::pin(async move { Ok(ctx) })
    }

    fn checkpoint(&self) -> BackendFuture<Result<SessionCheckpoint>> {
        let cp = self.inner.checkpoint();
        Box::pin(async move { Ok(cp) })
    }

    fn spawn(&self, options: SpawnOptions) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let h = self.inner.config.handle.clone();
        Box::pin(async move { h.spawn_with(options).await })
    }

    fn fork(&self, request: ForkRequest) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let h = self.inner.config.handle.clone();
        Box::pin(async move { h.fork(request).await })
    }

    fn flush(&self) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move { inner.persist_checkpoint().await })
    }

    fn shutdown(&self) -> BackendFuture<Result<()>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            inner.life.store(CLOSING, Ordering::Release);
            inner.cancel_turn(None);
            let _ = inner.persist_checkpoint().await;
            inner.life.store(STOPPED, Ordering::Release);
            Ok(())
        })
    }

    fn is_stopped(&self) -> bool {
        self.inner.life() == STOPPED
    }
}

pub fn decode_checkpoint_messages(cp: &SessionCheckpoint) -> Vec<PiMessage> {
    cp.payload()
        .decode::<Value>()
        .ok()
        .map(|v| decode_messages(&v))
        .unwrap_or_default()
}

fn utc_date_ymd(unix_ms: u64) -> String {
    let z = (unix_ms / 86_400_000) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{m:02}-{d:02}", y + i64::from(m <= 2))
}

fn template_drift_notice(pinned: &str, live: &str) -> String {
    let (pl, ll): (Vec<&str>, Vec<&str>) = (pinned.lines().collect(), live.lines().collect());
    let common = pl.iter().zip(&ll).take_while(|(l, r)| l == r).count();
    let delta = ll[common..].join("\n");
    let trimmed = delta.trim();
    if trimmed.is_empty() {
        "Session context updated; preserving original cached system prefix.".to_owned()
    } else {
        format!("Updated session context (preserving cached system prefix):\n{trimmed}")
    }
}
