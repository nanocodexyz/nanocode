use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use nanocode_agent_core::{
    TurnUsage,
    events::{
        AgentEvent, AgentEventData, AgentEventKind, AssistantEvent, ModelEvent, ReasoningEvent,
    },
    input::{Prompt, UserInput},
    session::{ToolOutcome, TranscriptItem},
};
use serde_json::{Value, json};

use crate::{
    acp::protocol::{
        ContentBlock, Cost, EmbeddedResourceBody, PromptCapabilities, RpcError, SessionUpdate,
        ToolCallContent, ToolCallLocation, ToolCallStatus, ToolCallUpdate, ToolKind, UsageUpdate,
    },
    tool_display::{
        CodeStatus, PatchChunk, PatchHunk, ToolCategory, cell_id_argument, describe_tool_in,
        extract_code, extract_edit_pairs, extract_text_from_value, extract_write_target,
        parse_patch_hunks, parse_tool_outcome, patch_text, resolve_path, script_title,
        truncate_chars,
    },
};

const CURSOR_PREFIX: &str = "acp-offset:";
const NANO_USD_PER_USD: f64 = 1_000_000_000.0;
const MAX_ERROR_TITLE_CHARS: usize = 96;

pub fn prompt_from_blocks(
    blocks: &[ContentBlock],
    capabilities: &PromptCapabilities,
) -> Result<Prompt, RpcError> {
    if blocks.is_empty() {
        return Err(RpcError::invalid_params(
            "prompt must contain at least one content block",
        ));
    }
    let mut parts = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block {
            ContentBlock::Text { text } => parts.push(UserInput::Text { text: text.clone() }),
            ContentBlock::Image {
                data, mime_type, ..
            } => {
                if !capabilities.image {
                    return Err(RpcError::invalid_params(
                        "image prompt blocks are not supported by this agent",
                    ));
                }
                if data.trim().is_empty() || mime_type.trim().is_empty() {
                    return Err(RpcError::invalid_params(
                        "image content block requires non-empty data and mimeType",
                    ));
                }
                parts.push(UserInput::Image {
                    image_url: format!("data:{mime_type};base64,{data}"),
                    detail: None,
                });
            }
            ContentBlock::Audio { .. } => {
                return Err(RpcError::invalid_params(
                    "audio prompt blocks are not supported by this agent",
                ));
            }
            ContentBlock::Resource { resource } => {
                if !capabilities.embedded_context {
                    return Err(RpcError::invalid_params(
                        "embedded resource blocks are not supported by this agent",
                    ));
                }
                match &resource.body {
                    EmbeddedResourceBody::Text { text } => parts.push(UserInput::Text {
                        text: format!("<resource uri=\"{}\">\n{}\n</resource>", resource.uri, text),
                    }),
                    EmbeddedResourceBody::Blob { blob } => {
                        let mime = resource.mime_type.as_deref().unwrap_or_default();
                        if mime.starts_with("image/")
                            && capabilities.image
                            && !blob.trim().is_empty()
                        {
                            parts.push(UserInput::Image {
                                image_url: format!("data:{mime};base64,{blob}"),
                                detail: None,
                            });
                        } else {
                            return Err(RpcError::invalid_params(format!(
                                "unsupported binary embedded resource mimeType: {mime}"
                            )));
                        }
                    }
                }
            }
            ContentBlock::ResourceLink {
                uri,
                name,
                title,
                description,
                ..
            } => {
                let mut line = format!("[resource: {name}]({uri})");
                if let Some(t) = title.as_deref().filter(|v| !v.trim().is_empty()) {
                    line.push_str(" - ");
                    line.push_str(t);
                }
                if let Some(d) = description.as_deref().filter(|v| !v.trim().is_empty()) {
                    line.push_str(": ");
                    line.push_str(d);
                }
                parts.push(UserInput::Text { text: line });
            }
        }
    }
    let prompt = match parts.as_slice() {
        [UserInput::Text { text }] => Prompt::new(text.clone()),
        _ => Prompt::content(parts),
    };
    prompt
        .validate()
        .map_err(|e| RpcError::invalid_params(e.to_string()))?;
    Ok(prompt)
}

#[must_use]
pub fn classify_tool_kind(name: &str) -> ToolKind {
    let cat = describe_tool_in(name, &Value::Null, Some(Path::new("/")), &BTreeMap::new()).category;
    if cat != ToolCategory::Other {
        return tool_kind(cat);
    }
    let lower = name.to_ascii_lowercase();
    let s = lower.as_str();
    if matches!(
        s,
        "read" | "read_file" | "view_file" | "cat" | "ls" | "list_dir"
    ) || s.starts_with("read_")
    {
        ToolKind::Read
    } else if matches!(
        s,
        "edit" | "write" | "write_file" | "multiedit" | "notebookedit" | "apply_patch"
    ) || s.starts_with("write_")
        || s.starts_with("edit_")
    {
        ToolKind::Edit
    } else if s.contains("delete") || s.contains("remove") {
        ToolKind::Delete
    } else if s.contains("move") || s.contains("rename") {
        ToolKind::Move
    } else if matches!(s, "glob" | "grep" | "find" | "search" | "rg")
        || s.contains("search")
        || s.contains("find")
    {
        ToolKind::Search
    } else if matches!(
        s,
        "bash" | "shell" | "exec" | "exec_command" | "wait" | "run_command"
    ) {
        ToolKind::Execute
    } else if s.contains("fetch") || s.contains("web") || s.contains("http") {
        ToolKind::Fetch
    } else if s.contains("think") || s.contains("plan") {
        ToolKind::Think
    } else {
        ToolKind::Other
    }
}

struct PendingCell {
    name: String,
    code: String,
    output: String,
    has_nested: bool,
}
struct Deferred {
    name: String,
    origin: Option<String>,
    session_id: Option<i64>,
    args: Value,
    raw_input: Option<Value>,
}
struct ActiveTool {
    name: String,
    title: String,
    args: Value,
    is_command: bool,
    is_edit: bool,
    terminal: bool,
    streamed: bool,
}
struct ActiveShell {
    call_id: String,
    terminal: bool,
    accumulated: String,
}

#[derive(Default)]
pub struct TurnStreamMapper {
    cwd: PathBuf,
    terminal_output: bool,
    streamed_messages: BTreeSet<String>,
    message_calls: BTreeMap<String, u32>,
    last_context_tokens: Option<u64>,
    agent_roles: BTreeMap<String, String>,
    pending_cells: BTreeMap<String, PendingCell>,
    yielded_cells: BTreeMap<String, String>,
    pending_deferred: BTreeMap<String, Deferred>,
    active_tools: BTreeMap<String, ActiveTool>,
    shell_sessions: BTreeMap<i64, ActiveShell>,
}

impl TurnStreamMapper {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_context(cwd: &Path, terminal_output: bool) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            terminal_output,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn for_replay(cwd: &Path, terminal_output: bool) -> Self {
        Self::with_context(cwd, terminal_output)
    }

    pub fn begin_turn(&mut self, terminal_output: bool) {
        self.terminal_output = terminal_output;
        self.streamed_messages.clear();
        self.message_calls.clear();
        self.last_context_tokens = None;
        self.pending_cells.clear();
        self.yielded_cells.clear();
        self.pending_deferred.clear();
        self.active_tools.clear();
    }

    #[must_use]
    pub const fn last_context_tokens(&self) -> Option<u64> {
        self.last_context_tokens
    }

    fn record_message(
        &mut self,
        item_id: Option<&str>,
        call_idx: u32,
        text: String,
        skip_seen: bool,
    ) -> Vec<SessionUpdate> {
        let key = item_id.map_or_else(|| format!("call-{call_idx}"), str::to_owned);
        if skip_seen && self.streamed_messages.contains(&key) {
            return Vec::new();
        }
        self.message_calls.entry(key.clone()).or_insert(call_idx);
        self.streamed_messages.insert(key);
        vec![SessionUpdate::AgentMessageChunk {
            content: ContentBlock::Text { text },
        }]
    }

    pub fn map_event(&mut self, event: &AgentEvent) -> Vec<SessionUpdate> {
        if matches!(
            event.kind,
            AgentEventKind::ModelAttemptRetrying
                | AgentEventKind::ToolCall
                | AgentEventKind::ToolNotification
                | AgentEventKind::ToolResult
        ) {
            let Ok(p) = serde_json::from_str::<Value>(event.payload.get()) else {
                return Vec::new();
            };
            return match event.kind {
                AgentEventKind::ModelAttemptRetrying => {
                    if let Some(n) = p["model_call_index"].as_u64() {
                        let call = u32::try_from(n).unwrap_or(u32::MAX);
                        self.message_calls.retain(|k, o| {
                            if *o == call {
                                self.streamed_messages.remove(k);
                                false
                            } else {
                                true
                            }
                        });
                    }
                    Vec::new()
                }
                AgentEventKind::ToolCall => {
                    let Some(id) = p["call_id"].as_str() else {
                        return Vec::new();
                    };
                    let raw = p.get("arguments");
                    self.on_tool_call(
                        id.into(),
                        p["tool"].as_str().unwrap_or_default().into(),
                        decode_args(raw),
                        raw.cloned(),
                        p["parent_call_id"].as_str().map(str::to_owned),
                    )
                }
                AgentEventKind::ToolNotification => {
                    let Some(id) = p["call_id"].as_str() else {
                        return Vec::new();
                    };
                    let data = p["text"]
                        .as_str()
                        .or_else(|| p["data"].as_str())
                        .unwrap_or_default();
                    let Some(active) = (!data.is_empty())
                        .then(|| self.active_tools.get_mut(id))
                        .flatten()
                    else {
                        return Vec::new();
                    };
                    active.streamed = true;
                    if active.is_command && active.terminal {
                        return vec![term_out(id, data)];
                    }
                    vec![upd(
                        id,
                        ToolCallStatus::InProgress,
                        Some(vec![text_block(data.into())]),
                        None,
                    )]
                }
                AgentEventKind::ToolResult => {
                    let Some(id) = p["call_id"].as_str() else {
                        return Vec::new();
                    };
                    let raw = p
                        .get("result")
                        .map(extract_text_from_value)
                        .unwrap_or_default();
                    let structured = p.get("structured_result").unwrap_or(&Value::Null);
                    self.on_tool_result(
                        id,
                        p["tool"].as_str().unwrap_or_default(),
                        &raw,
                        structured,
                        p["status"].as_str() != Some("completed"),
                    )
                }
                _ => Vec::new(),
            };
        }
        let Ok(data) = event.data() else {
            return Vec::new();
        };
        match data {
            AgentEventData::Assistant(AssistantEvent::Delta(d)) if !d.text.is_empty() => {
                self.record_message(d.item_id.as_deref(), d.model_call_index, d.text, false)
            }
            AgentEventData::Assistant(AssistantEvent::Message(m)) if !m.text.is_empty() => {
                self.record_message(m.item_id.as_deref(), m.model_call_index, m.text, true)
            }
            AgentEventData::Reasoning(ReasoningEvent::SummaryDelta(d)) if !d.text.is_empty() => {
                vec![SessionUpdate::AgentThoughtChunk {
                    content: ContentBlock::Text { text: d.text },
                }]
            }
            AgentEventData::Model(ModelEvent::CallCompleted(c)) => {
                if let Some(u) = c.usage {
                    let tokens = u.input_tokens.saturating_add(u.output_tokens);
                    if tokens > 0 {
                        self.last_context_tokens = Some(tokens);
                    }
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    pub fn finish_turn(&mut self, cancelled: bool) -> Vec<SessionUpdate> {
        let mut out = Vec::new();
        for (id, active) in std::mem::take(&mut self.active_tools) {
            out.push(if active.terminal {
                term_exit(&id, ToolCallStatus::Failed, None, None)
            } else {
                upd(&id, ToolCallStatus::Failed, None, None)
            });
        }
        let shell_status = done_status(cancelled);
        for (_, s) in std::mem::take(&mut self.shell_sessions) {
            out.push(finalize_shell(&s, shell_status, None, None));
        }
        for (id, cell) in std::mem::take(&mut self.pending_cells) {
            if !cell.has_nested {
                out.extend(emit_script(
                    &id,
                    &cell,
                    ToolCallStatus::Failed,
                    &cell.output,
                    None,
                ));
            }
        }
        self.yielded_cells.clear();
        self.pending_deferred.clear();
        out
    }

    #[must_use]
    pub fn fallback_final_message(&self, final_message: &str) -> Option<SessionUpdate> {
        (self.streamed_messages.is_empty() && !final_message.is_empty()).then(|| {
            SessionUpdate::AgentMessageChunk {
                content: ContentBlock::Text {
                    text: final_message.to_owned(),
                },
            }
        })
    }

    pub fn replay_items(&mut self, items: &[TranscriptItem]) -> Vec<SessionUpdate> {
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            match item {
                TranscriptItem::User(text)
                    if !text.trim().is_empty()
                        && !text.trim_start().starts_with("<turn_aborted>") =>
                {
                    out.push(SessionUpdate::UserMessageChunk {
                        content: ContentBlock::Text { text: text.clone() },
                    });
                }
                TranscriptItem::Assistant(text) if !text.is_empty() => {
                    out.push(SessionUpdate::AgentMessageChunk {
                        content: ContentBlock::Text { text: text.clone() },
                    });
                }
                TranscriptItem::Reasoning(text) if !text.is_empty() => {
                    out.push(SessionUpdate::AgentThoughtChunk {
                        content: ContentBlock::Text { text: text.clone() },
                    });
                }
                TranscriptItem::Tool {
                    call_id,
                    name,
                    arguments,
                    parent_call_id,
                } => {
                    let args = unwrap_transcript_arguments(arguments);
                    let raw = (!args.is_null()).then(|| args.clone());
                    out.extend(self.on_tool_call(
                        call_id.clone(),
                        name.clone(),
                        args,
                        raw,
                        parent_call_id.clone(),
                    ));
                }
                TranscriptItem::ToolResult {
                    call_id,
                    output,
                    outcome,
                } => {
                    let rf = matches!(outcome, ToolOutcome::Failed | ToolOutcome::Unknown);
                    let (raw, structured, failed) = unwrap_transcript_result(output, rf);
                    out.extend(self.on_tool_result(call_id, "", &raw, &structured, failed));
                }
                _ => {}
            }
        }
        out.extend(self.finish_turn(false));
        out
    }

    fn on_tool_call(
        &mut self,
        id: String,
        tool: String,
        args: Value,
        raw_input: Option<Value>,
        parent_hint: Option<String>,
    ) -> Vec<SessionUpdate> {
        if let Some(pid) = parent_cell_id(&id, parent_hint.as_deref()) {
            let origin = self.yielded_cells.get(&pid).cloned().unwrap_or(pid);
            if let Some(cell) = self.pending_cells.get_mut(&origin) {
                cell.has_nested = true;
            }
        }
        if matches!(tool.as_str(), "exec" | "code_mode" | "js") {
            let cell = PendingCell {
                name: tool,
                code: extract_code(&args),
                output: String::new(),
                has_nested: false,
            };
            let leak =
                crate::sim::mutated(crate::sim::Mutation::AcpExposesNestedCodeCell).then(|| {
                    simple_call(
                        &id,
                        script_title(&cell.code),
                        &cell.name,
                        ToolKind::Other,
                        None,
                    )
                });
            self.pending_cells.insert(id, cell);
            return leak.into_iter().collect();
        }
        if matches!(tool.as_str(), "wait" | "write_stdin") {
            let origin = (tool == "wait")
                .then(|| cell_id_argument(&args).and_then(|c| self.yielded_cells.get(&c).cloned()))
                .flatten();
            let session_id = (tool == "write_stdin")
                .then(|| args["session_id"].as_i64())
                .flatten();
            self.pending_deferred.insert(
                id,
                Deferred {
                    name: tool,
                    origin,
                    session_id,
                    args,
                    raw_input,
                },
            );
            return Vec::new();
        }
        let s = describe_tool_in(&tool, &args, Some(&self.cwd), &self.agent_roles);
        let kind = if s.category == ToolCategory::Other {
            classify_tool_kind(&tool)
        } else {
            tool_kind(s.category)
        };
        let term = s.is_command
            && self.terminal_output
            && !crate::sim::mutated(crate::sim::Mutation::AcpDropsCommandTerminalMeta);
        let wd = s
            .workdir
            .as_deref()
            .filter(|d| !d.trim().is_empty())
            .map(|d| resolve_path(&self.cwd, d));
        let cwd = wd.as_deref().unwrap_or(&self.cwd);
        let meta = term.then(
            || json!({ "terminal_info": { "terminal_id": id, "cwd": cwd.display().to_string() } }),
        );
        let content = term.then(|| {
            vec![ToolCallContent::Terminal {
                terminal_id: id.clone(),
            }]
        });
        let locs = tool_locations(&s.files, s.line, &self.cwd);
        self.active_tools.insert(
            id.clone(),
            ActiveTool {
                name: tool.clone(),
                title: s.acp_title.clone(),
                args,
                is_command: s.is_command,
                is_edit: s.is_edit,
                terminal: term,
                streamed: false,
            },
        );
        vec![SessionUpdate::ToolCall {
            tool_call_id: id,
            title: s.acp_title,
            name: Some(tool),
            kind,
            status: ToolCallStatus::InProgress,
            content,
            locations: (!locs.is_empty()).then_some(locs),
            raw_input,
            meta,
        }]
    }

    fn on_tool_result(
        &mut self,
        id: &str,
        hint: &str,
        raw: &str,
        structured: &Value,
        failed: bool,
    ) -> Vec<SessionUpdate> {
        if let Some(mut cell) = self.pending_cells.remove(id) {
            let parsed = parse_tool_outcome(&cell.name, raw, structured, true);
            append_output(&mut cell.output, &parsed.text);
            if parsed.code_status == Some(CodeStatus::Yielded)
                && let Some(yid) = parsed.yielded_cell_id
            {
                self.yielded_cells.insert(yid, id.into());
                self.pending_cells.insert(id.into(), cell);
                return Vec::new();
            }
            return settle_cell(
                id,
                &cell,
                parsed.code_status,
                failed,
                raw_output(raw, structured),
            );
        }
        if let Some(def) = self.pending_deferred.remove(id) {
            return self.finish_deferred(id, def, raw, structured, failed);
        }
        let Some(active) = self.active_tools.remove(id) else {
            let name = if hint.is_empty() { "tool" } else { hint };
            let title = if hint.is_empty() {
                "Tool result".to_owned()
            } else {
                describe_tool_in(hint, &Value::Null, Some(&self.cwd), &self.agent_roles).acp_title
            };
            return vec![
                simple_call(id, title, name, classify_tool_kind(name), None),
                upd(
                    id,
                    done_status(failed),
                    opt_text(raw.into()),
                    Some(raw_output(raw, structured)),
                ),
            ];
        };
        let name = if active.name.is_empty() {
            hint
        } else {
            active.name.as_str()
        };
        self.record_agent_role(name, &active.args, raw, structured);
        if active.is_command {
            return self.finish_command(id, &active, name, raw, structured, failed);
        }
        if active.is_edit {
            return self.finish_edit(id, &active, name, raw, structured, failed);
        }
        vec![upd(
            id,
            done_status(failed),
            opt_text(raw.into()),
            Some(raw_output(raw, structured)),
        )]
    }

    fn finish_deferred(
        &mut self,
        id: &str,
        def: Deferred,
        raw: &str,
        structured: &Value,
        failed: bool,
    ) -> Vec<SessionUpdate> {
        let parsed = parse_tool_outcome(&def.name, raw, structured, true);
        let raw_out = raw_output(raw, structured);
        if def.name == "wait" {
            if parsed.code_status == Some(CodeStatus::Yielded) {
                if let Some(oid) = def.origin.as_deref()
                    && let Some(cell) = self.pending_cells.get_mut(oid)
                {
                    append_output(&mut cell.output, &parsed.text);
                }
                return Vec::new();
            }
            if let Some(oid) = def.origin.as_deref()
                && let Some(mut cell) = self.pending_cells.remove(oid)
            {
                self.yielded_cells.retain(|_, v| v != oid);
                append_output(&mut cell.output, &parsed.text);
                return settle_cell(oid, &cell, parsed.code_status, failed, raw_out);
            }
            let is_err = failed
                || matches!(
                    parsed.code_status,
                    Some(CodeStatus::Failed | CodeStatus::Cancelled)
                );
            return self.maybe_emit_deferred(id, def, is_err, parsed.text, raw_out);
        }
        if let Some(sid) = def.session_id.or(parsed.session_id)
            && let Some(mut sh) = self.shell_sessions.remove(&sid)
        {
            let mut out = Vec::new();
            if !parsed.text.is_empty() {
                sh.accumulated.push_str(&parsed.text);
                if sh.terminal {
                    out.push(term_out(&sh.call_id, &parsed.text));
                }
            }
            if parsed.exit_code.is_some() || failed {
                out.push(finalize_shell(
                    &sh,
                    cmd_status(parsed.exit_code, failed),
                    parsed.exit_code,
                    Some(raw_out),
                ));
            } else {
                self.shell_sessions.insert(sid, sh);
            }
            return out;
        }
        let is_err = failed || parsed.exit_code.is_some_and(|c| c != 0);
        self.maybe_emit_deferred(id, def, is_err, parsed.text, raw_out)
    }

    fn maybe_emit_deferred(
        &self,
        id: &str,
        def: Deferred,
        is_err: bool,
        text: String,
        raw_out: Value,
    ) -> Vec<SessionUpdate> {
        if !is_err && text.trim().is_empty() {
            return Vec::new();
        }
        let title =
            describe_tool_in(&def.name, &def.args, Some(&self.cwd), &self.agent_roles).acp_title;
        vec![
            simple_call(id, title, &def.name, ToolKind::Other, def.raw_input),
            upd(id, done_status(is_err), opt_text(text), Some(raw_out)),
        ]
    }

    fn finish_command(
        &mut self,
        id: &str,
        active: &ActiveTool,
        name: &str,
        raw: &str,
        structured: &Value,
        failed: bool,
    ) -> Vec<SessionUpdate> {
        let parsed = parse_tool_outcome(name, raw, structured, true);
        if let Some(sid) = parsed.session_id
            && parsed.exit_code.is_none()
            && !failed
        {
            let out = (active.terminal && !parsed.text.is_empty() && !active.streamed)
                .then(|| term_out(id, &parsed.text))
                .into_iter()
                .collect();
            self.shell_sessions.insert(
                sid,
                ActiveShell {
                    call_id: id.into(),
                    terminal: active.terminal,
                    accumulated: parsed.text,
                },
            );
            return out;
        }
        let exit_code = parsed
            .exit_code
            .or((!failed && !parsed.background).then_some(0));
        let st = cmd_status(exit_code, failed);
        let raw_out = Some(raw_output(raw, structured));
        if active.terminal {
            let mut out = Vec::new();
            if !parsed.text.is_empty() && !active.streamed {
                out.push(term_out(id, &parsed.text));
            }
            out.push(term_exit(id, st, exit_code, raw_out));
            return out;
        }
        vec![upd(id, st, opt_text(parsed.text), raw_out)]
    }

    fn finish_edit(
        &mut self,
        id: &str,
        active: &ActiveTool,
        name: &str,
        raw: &str,
        structured: &Value,
        failed: bool,
    ) -> Vec<SessionUpdate> {
        let raw_out = Some(raw_output(raw, structured));
        if failed && !crate::sim::mutated(crate::sim::Mutation::AcpShowsFailedPatchDiff) {
            let clean = raw.trim();
            return vec![SessionUpdate::ToolCallUpdate {
                update: ToolCallUpdate {
                    tool_call_id: id.into(),
                    title: failed_edit_title(&active.title, clean),
                    status: Some(ToolCallStatus::Failed),
                    content: opt_text(clean.into()),
                    raw_output: raw_out,
                    ..ToolCallUpdate::default()
                },
            }];
        }
        let items = build_edit_content(name, &active.args, &self.cwd, structured);
        let content = if items.is_empty() {
            (!raw.trim().is_empty()).then(|| vec![text_block(raw.into())])
        } else {
            Some(items)
        };
        vec![upd(id, done_status(failed), content, raw_out)]
    }

    fn record_agent_role(&mut self, name: &str, args: &Value, raw: &str, structured: &Value) {
        if name == "close_agent" {
            if let Some(id) = args.get("agent_id").and_then(json_id) {
                self.agent_roles.remove(&id);
            }
            return;
        }
        if name != "spawn_agent" {
            return;
        }
        let Some(role) = args["role"].as_str().filter(|r| !r.trim().is_empty()) else {
            return;
        };
        let id = structured.get("agent_id").and_then(json_id).or_else(|| {
            serde_json::from_str::<Value>(raw)
                .ok()
                .and_then(|v| v.get("agent_id").and_then(json_id))
        });
        if let Some(id) = id {
            self.agent_roles.insert(id, role.into());
        }
    }
}

const fn done_status(failed: bool) -> ToolCallStatus {
    if failed {
        ToolCallStatus::Failed
    } else {
        ToolCallStatus::Completed
    }
}

fn raw_output(raw: &str, structured: &Value) -> Value {
    if structured.is_null() {
        Value::String(raw.to_owned())
    } else {
        structured.clone()
    }
}

fn opt_text(text: String) -> Option<Vec<ToolCallContent>> {
    (!text.is_empty()).then(|| vec![text_block(text)])
}

const fn text_block(text: String) -> ToolCallContent {
    ToolCallContent::Content {
        content: ContentBlock::Text { text },
    }
}

const fn tool_kind(cat: ToolCategory) -> ToolKind {
    match cat {
        ToolCategory::Read => ToolKind::Read,
        ToolCategory::Edit => ToolKind::Edit,
        ToolCategory::Delete => ToolKind::Delete,
        ToolCategory::Move => ToolKind::Move,
        ToolCategory::Search => ToolKind::Search,
        ToolCategory::Execute => ToolKind::Execute,
        ToolCategory::Think => ToolKind::Think,
        ToolCategory::Fetch => ToolKind::Fetch,
        ToolCategory::Other => ToolKind::Other,
    }
}

fn tool_locations(files: &[String], line: Option<u32>, cwd: &Path) -> Vec<ToolCallLocation> {
    let mut out: Vec<ToolCallLocation> = Vec::new();
    for raw in files.iter().filter(|r| !r.trim().is_empty()) {
        let path = resolve_path(cwd, raw).display().to_string();
        if !out.iter().any(|l| l.path == path) {
            out.push(ToolCallLocation { path, line });
        }
    }
    out
}

fn parent_cell_id(call_id: &str, explicit: Option<&str>) -> Option<String> {
    if let Some(p) = explicit.filter(|p| !p.is_empty()) {
        return Some(p.into());
    }
    let (pre, suf) = call_id.rsplit_once("/code-")?;
    (!pre.is_empty() && !suf.is_empty() && suf.bytes().all(|b| b.is_ascii_digit()))
        .then(|| pre.into())
}

fn unwrap_transcript_arguments(raw: &str) -> Value {
    let t = raw.trim();
    if t.is_empty() {
        return Value::Null;
    }
    let Ok(v) = serde_json::from_str::<Value>(t) else {
        return Value::String(raw.into());
    };
    let Some(m) = v.as_object() else { return v };
    let inner = match m.get("type").and_then(Value::as_str) {
        Some("function_call" | "toolCall") => m.get("arguments"),
        Some("custom_tool_call" | "tool_use" | "server_tool_use" | "mcp_tool_use") => {
            m.get("input")
        }
        _ => m
            .get("functionCall")
            .or_else(|| m.get("function_call"))
            .and_then(|f| f.get("args")),
    };
    match inner {
        Some(Value::String(s)) if matches!(s.trim().as_bytes().first(), Some(b'{' | b'[')) => {
            serde_json::from_str(s.trim()).unwrap_or_else(|_| Value::String(s.clone()))
        }
        Some(other) => other.clone(),
        None => v,
    }
}

fn unwrap_transcript_result(raw: &str, raw_failed: bool) -> (String, Value, bool) {
    let t = raw.trim();
    if t.starts_with('{')
        && let Ok(Value::Object(m)) = serde_json::from_str::<Value>(t)
    {
        let text_of = |k: &str| m.get(k).map(extract_text_from_value).unwrap_or_default();
        let is_err = || m.get("is_error").and_then(Value::as_bool) == Some(true);
        let failed_ok = || m.get("success").and_then(Value::as_bool) == Some(false);
        match m.get("type").and_then(Value::as_str) {
            Some("function_call_output" | "custom_tool_call_output")
                if m.contains_key("output") =>
            {
                return (text_of("output"), Value::Null, raw_failed);
            }
            Some("tool_result") => {
                return (text_of("content"), Value::Null, raw_failed || is_err());
            }
            _ => {}
        }
        if m.contains_key("output")
            && (m.contains_key("success") || m.contains_key("structured_result"))
        {
            let structured = m.get("structured_result").cloned().unwrap_or(Value::Null);
            return (text_of("output"), structured, raw_failed || failed_ok());
        }
        if m.contains_key("tool_name") && m.contains_key("content") {
            return (
                text_of("content"),
                Value::Null,
                raw_failed || is_err() || failed_ok(),
            );
        }
    }
    (raw.into(), Value::Null, raw_failed)
}

fn script_card_content(code: &str, output: &str, failed: bool) -> Vec<ToolCallContent> {
    let mut parts = Vec::new();
    if !code.trim_end().is_empty() {
        parts.push(fenced("js", code.trim_end()));
    }
    let out = output.trim_start_matches('\n');
    let out = if failed {
        out.strip_prefix("Script error:\n")
            .or_else(|| out.strip_prefix("Script failed:\n"))
            .unwrap_or(out)
    } else {
        out
    };
    if !out.trim().is_empty() {
        parts.push(format!(
            "{}\n{}",
            if failed { "Error:" } else { "Output:" },
            fenced("", out.trim())
        ));
    }
    if parts.is_empty() {
        Vec::new()
    } else {
        vec![text_block(parts.join("\n\n"))]
    }
}

fn fenced(lang: &str, body: &str) -> String {
    let bt = char::from(b'`');
    let n = body
        .split(|c| c != bt)
        .map(str::len)
        .max()
        .unwrap_or(0)
        .max(2)
        + 1;
    let f: String = std::iter::repeat_n(bt, n).collect();
    format!("{f}{lang}\n{body}\n{f}")
}

fn lang_for_path(path: &str) -> &'static str {
    match Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
    {
        "rs" => "rust",
        "py" => "python",
        "js" | "mjs" | "cjs" => "js",
        "ts" | "tsx" => "ts",
        "json" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "md" => "markdown",
        "sh" | "bash" => "bash",
        "html" => "html",
        "css" => "css",
        "sql" => "sql",
        "go" => "go",
        _ => "",
    }
}

fn failed_edit_title(base: &str, err: &str) -> Option<String> {
    let r = err.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(format!(
        "{base} — {}",
        truncate_chars(r, MAX_ERROR_TITLE_CHARS)
    ))
}

fn build_edit_content(
    name: &str,
    args: &Value,
    cwd: &Path,
    structured: &Value,
) -> Vec<ToolCallContent> {
    let diff = |path: String, old_text: Option<String>, new_text: String| ToolCallContent::Diff {
        path,
        old_text,
        new_text,
    };
    let resolve = |p: &str| resolve_path(cwd, p).display().to_string();
    match name {
        "apply_patch" => {
            let mut out = Vec::new();
            for h in parse_patch_hunks(&patch_text(args)) {
                match h {
                    PatchHunk::Add { path, content } => {
                        out.push(diff(resolve(&path), None, content))
                    }
                    PatchHunk::Delete { .. } => {}
                    PatchHunk::Update {
                        path,
                        move_to,
                        chunks,
                    } => {
                        let p = resolve(move_to.as_deref().unwrap_or(&path));
                        for c in &chunks {
                            let (o, n) = format_chunk(c);
                            out.push(diff(p.clone(), Some(o), n));
                        }
                    }
                }
            }
            out
        }
        "Edit" | "edit_file" | "MultiEdit" | "edit" | "NotebookEdit" => {
            let (path, edits) = extract_edit_pairs(args);
            if path.trim().is_empty() {
                return Vec::new();
            }
            let p = resolve(&path);
            edits
                .into_iter()
                .filter(|(o, n)| !o.is_empty() || !n.is_empty())
                .map(|(o, n)| diff(p.clone(), Some(o), n))
                .collect()
        }
        "Write" | "write" | "write_file" => {
            let (path, content) = extract_write_target(args);
            if path.trim().is_empty() {
                return Vec::new();
            }
            let p = resolve(&path);
            if args["Append"].as_bool() != Some(true) {
                if let Some(orig) = structured["originalFile"]
                    .as_str()
                    .or_else(|| structured["old_content"].as_str())
                {
                    return vec![diff(p, Some(orig.to_owned()), content)];
                }
                if structured["type"].as_str() == Some("create") {
                    return vec![diff(p, None, content)];
                }
            }
            if content.is_empty() {
                Vec::new()
            } else {
                vec![text_block(fenced(lang_for_path(&path), content.trim_end()))]
            }
        }
        _ => Vec::new(),
    }
}

fn format_chunk(c: &PatchChunk) -> (String, String) {
    let (mut o, mut n) = (c.old_lines.join("\n"), c.new_lines.join("\n"));
    if !c.old_lines.is_empty() && !c.is_end_of_file {
        o.push('\n');
    }
    if !c.new_lines.is_empty() && !c.is_end_of_file {
        n.push('\n');
    }
    (o, n)
}

fn append_output(buf: &mut String, part: &str) {
    if part.is_empty() {
        return;
    }
    if !buf.is_empty() && !buf.ends_with('\n') && !part.starts_with('\n') {
        buf.push('\n');
    }
    buf.push_str(part);
}

fn settle_cell(
    id: &str,
    cell: &PendingCell,
    st: Option<CodeStatus>,
    raw_failed: bool,
    raw_out: Value,
) -> Vec<SessionUpdate> {
    let failed = raw_failed || matches!(st, Some(CodeStatus::Failed | CodeStatus::Cancelled));
    if cell.has_nested
        && !failed
        && !crate::sim::mutated(crate::sim::Mutation::AcpExposesNestedCodeCell)
    {
        return Vec::new();
    }
    emit_script(id, cell, done_status(failed), &cell.output, Some(raw_out))
}

fn emit_script(
    id: &str,
    cell: &PendingCell,
    status: ToolCallStatus,
    out: &str,
    raw_out: Option<Value>,
) -> Vec<SessionUpdate> {
    let content = script_card_content(&cell.code, out, status == ToolCallStatus::Failed);
    vec![
        simple_call(
            id,
            script_title(&cell.code),
            &cell.name,
            ToolKind::Other,
            None,
        ),
        upd(
            id,
            status,
            (!content.is_empty()).then_some(content),
            raw_out,
        ),
    ]
}

fn simple_call(
    id: &str,
    title: String,
    name: &str,
    kind: ToolKind,
    raw_input: Option<Value>,
) -> SessionUpdate {
    SessionUpdate::ToolCall {
        tool_call_id: id.into(),
        title,
        name: Some(name.into()),
        kind,
        status: ToolCallStatus::InProgress,
        content: None,
        locations: None,
        raw_input,
        meta: None,
    }
}

fn upd(
    id: &str,
    status: ToolCallStatus,
    content: Option<Vec<ToolCallContent>>,
    raw_output: Option<Value>,
) -> SessionUpdate {
    SessionUpdate::ToolCallUpdate {
        update: ToolCallUpdate {
            tool_call_id: id.into(),
            status: Some(status),
            content,
            raw_output,
            ..ToolCallUpdate::default()
        },
    }
}

fn term_out(id: &str, data: &str) -> SessionUpdate {
    SessionUpdate::ToolCallUpdate {
        update: ToolCallUpdate {
            tool_call_id: id.into(),
            meta: Some(json!({ "terminal_output": { "terminal_id": id, "data": data } })),
            ..ToolCallUpdate::default()
        },
    }
}

fn term_exit(
    id: &str,
    status: ToolCallStatus,
    exit_code: Option<i64>,
    raw_output: Option<Value>,
) -> SessionUpdate {
    SessionUpdate::ToolCallUpdate {
        update: ToolCallUpdate {
            tool_call_id: id.into(),
            status: Some(status),
            raw_output,
            meta: Some(
                json!({ "terminal_exit": { "terminal_id": id, "exit_code": exit_code, "signal": Value::Null } }),
            ),
            ..ToolCallUpdate::default()
        },
    }
}

fn cmd_status(code: Option<i64>, raw_failed: bool) -> ToolCallStatus {
    let failed = raw_failed || code.is_some_and(|c| c != 0);
    done_status(failed && !crate::sim::mutated(crate::sim::Mutation::AcpMarksNonZeroExitCompleted))
}

fn finalize_shell(
    sh: &ActiveShell,
    status: ToolCallStatus,
    code: Option<i64>,
    raw_out: Option<Value>,
) -> SessionUpdate {
    if sh.terminal {
        term_exit(&sh.call_id, status, code, raw_out)
    } else {
        upd(
            &sh.call_id,
            status,
            opt_text(sh.accumulated.clone()),
            raw_out,
        )
    }
}

fn json_id(v: &Value) -> Option<String> {
    v.as_u64()
        .map(|n| n.to_string())
        .or_else(|| v.as_str().map(str::to_owned))
}

#[must_use]
pub fn usage_meta(usage: &TurnUsage) -> Value {
    let mut map = serde_json::Map::from_iter([
        ("inputTokens".into(), json!(usage.input_tokens())),
        (
            "cachedInputTokens".into(),
            json!(usage.cached_input_tokens()),
        ),
        (
            "cacheWriteInputTokens".into(),
            json!(usage.cache_write_input_tokens()),
        ),
        ("outputTokens".into(), json!(usage.output_tokens())),
        (
            "reasoningOutputTokens".into(),
            json!(usage.reasoning_output_tokens()),
        ),
        ("totalTokens".into(), json!(usage.total_tokens())),
    ]);
    if let Some(cost) = usage.estimated_cost() {
        map.insert(
            "costUsd".into(),
            json!(cost.amount().nano_usd() as f64 / NANO_USD_PER_USD),
        );
    }
    json!({ "usage": Value::Object(map) })
}

#[must_use]
pub fn usage_update(
    used_tokens: u64,
    context_window_tokens: u64,
    cumulative_nano_usd: Option<u64>,
) -> Option<SessionUpdate> {
    (context_window_tokens > 0).then(|| SessionUpdate::UsageUpdate {
        usage: UsageUpdate {
            used: used_tokens,
            size: context_window_tokens,
            cost: cumulative_nano_usd.map(|nano| Cost {
                amount: nano as f64 / NANO_USD_PER_USD,
                currency: "USD".to_owned(),
            }),
        },
    })
}

#[must_use]
pub fn replay_transcript(items: &[TranscriptItem]) -> Vec<SessionUpdate> {
    replay_transcript_with(items, Path::new(""), false)
}

#[must_use]
pub fn replay_transcript_with(
    items: &[TranscriptItem],
    cwd: &Path,
    terminal_output: bool,
) -> Vec<SessionUpdate> {
    TurnStreamMapper::for_replay(cwd, terminal_output).replay_items(items)
}

#[must_use]
pub fn encode_cursor(offset: usize) -> String {
    format!("{CURSOR_PREFIX}{offset}")
}

pub fn decode_cursor(cursor: &str) -> Result<usize, RpcError> {
    cursor
        .strip_prefix(CURSOR_PREFIX)
        .and_then(|rest| rest.parse().ok())
        .ok_or_else(|| RpcError::invalid_params("invalid session/list cursor"))
}

#[must_use]
pub fn format_unix_ms_iso8601(ms: u64) -> String {
    let total_secs = ms / 1_000;
    let (days, rem) = ((total_secs / 86_400) as i64, total_secs % 86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        (rem % 3_600) / 60,
        rem % 60
    )
}

const fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

fn decode_args(raw: Option<&Value>) -> Value {
    match raw {
        Some(Value::String(s)) => {
            serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.clone()))
        }
        Some(other) => other.clone(),
        None => Value::Null,
    }
}
