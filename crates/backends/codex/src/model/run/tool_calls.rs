use super::*;
use crate::client::responses::FunctionOutputContent;
use nanocode_code_mode::{
    code_mode::{CodeModeCell, NestedToolCall},
    contract::ToolOutputContent,
};
use nanocode_sync::{Slot, Swap, SwapOption};
use nanocode_tool_host::deadline::{Cap, Deadline};
use nanocode_types::preview;

#[derive(Clone)]
pub(super) struct ActiveToolCall {
    pub(super) call_id: String,
    pub(super) name: String,
    pub(super) kind: CodeCallKind,
    pub(super) started_at: Instant,
    pub(super) shell_abort_format: bool,
    pub(super) completion: Arc<Slot<CompletedToolCall>>,
    pub(super) progress: Arc<Swap<ActiveToolProgress>>,
    pub(super) execution_started_at: Arc<SwapOption<Instant>>,
    pub(super) span: nanocode_trace::Span,
}

#[derive(Clone, Default)]
pub(super) struct ActiveToolProgress {
    pub(super) nested_tool_calls: u32,
    pub(super) active_nested: Vec<(String, String, Instant)>,
}

#[derive(Deserialize)]
#[serde(try_from = "CompletedToolCallRecord")]
pub(super) struct CompletedToolCall {
    pub(super) cell: Option<CodeModeCell>,
    pub(super) call_id: String,
    pub(super) tool: String,
    pub(super) success: bool,
    pub(super) duration_ns: u64,
    pub(super) work_duration_ns: u64,
    pub(super) output: ToolOutputBody,
    pub(super) structured_result: Value,
    pub(super) metadata: Option<Box<RawValue>>,
    pub(super) response_items: Vec<ResponseItem>,
    pub(super) truncated: bool,
}

#[derive(Deserialize)]
struct CompletedToolCallRecord {
    cell: Option<CodeModeCell>,
    call_id: String,
    tool: String,
    success: bool,
    duration_ns: u64,
    work_duration_ns: u64,
    #[serde(default)]
    output: Option<ToolOutputBody>,
    #[serde(default, deserialize_with = "present_value")]
    structured_result: Option<Value>,
    metadata: Option<Box<RawValue>>,
    response_items: Vec<ResponseItem>,
    #[serde(default)]
    truncated: bool,
}

fn present_value<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

impl TryFrom<CompletedToolCallRecord> for CompletedToolCall {
    type Error = &'static str;

    fn try_from(r: CompletedToolCallRecord) -> std::result::Result<Self, Self::Error> {
        let output = match r.output {
            Some(output) => output,
            None => primary_output(&r.response_items)
                .and_then(restored_output)
                .ok_or("tool step record has no output")?,
        };
        let structured_result = r
            .structured_result
            .unwrap_or_else(|| output.structured_result());
        Ok(Self {
            cell: r.cell,
            call_id: r.call_id,
            tool: r.tool,
            success: r.success,
            duration_ns: r.duration_ns,
            work_duration_ns: r.work_duration_ns,
            output,
            structured_result,
            metadata: r.metadata,
            response_items: r.response_items,
            truncated: r.truncated,
        })
    }
}

impl Serialize for CompletedToolCall {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Record<'a> {
            cell: &'a Option<CodeModeCell>,
            call_id: &'a str,
            tool: &'a str,
            success: bool,
            duration_ns: u64,
            work_duration_ns: u64,
            #[serde(skip_serializing_if = "Option::is_none")]
            output: Option<&'a ToolOutputBody>,
            #[serde(skip_serializing_if = "Option::is_none")]
            structured_result: Option<&'a Value>,
            metadata: &'a Option<Box<RawValue>>,
            response_items: &'a [ResponseItem],
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            truncated: bool,
        }
        let in_items = primary_output(&self.response_items)
            .is_some_and(|p| restorable_output(&self.output, p));
        let derived = match (&self.output, &self.structured_result) {
            (ToolOutputBody::Text(t), Value::String(v)) => t == v,
            (ToolOutputBody::Text(_), _) => false,
            (ToolOutputBody::Content(_), v) => self.output.structured_result() == *v,
        };
        Record {
            cell: &self.cell,
            call_id: &self.call_id,
            tool: &self.tool,
            success: self.success,
            duration_ns: self.duration_ns,
            work_duration_ns: self.work_duration_ns,
            output: (!in_items).then_some(&self.output),
            structured_result: (!derived).then_some(&self.structured_result),
            metadata: &self.metadata,
            response_items: &self.response_items,
            truncated: self.truncated,
        }
        .serialize(s)
    }
}

fn primary_output(items: &[ResponseItem]) -> Option<&FunctionOutputBody> {
    match items.first()? {
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => Some(output),
        _ => None,
    }
}

fn restorable_output(output: &ToolOutputBody, primary: &FunctionOutputBody) -> bool {
    match (output, primary) {
        (ToolOutputBody::Text(t), FunctionOutputBody::Text(p)) => t == &**p,
        (ToolOutputBody::Content(c), FunctionOutputBody::Content(p)) => {
            c.len() == p.len()
                && c.iter().zip(p).all(|pair| match pair {
                    (
                        ToolOutputContent::InputText { text: a },
                        FunctionOutputContent::InputText { text: b },
                    ) => a == &**b,
                    (
                        ToolOutputContent::InputAudio { audio_url: a },
                        FunctionOutputContent::InputAudio { audio_url: b },
                    ) => a == &**b,
                    (
                        ToolOutputContent::InputFile {
                            file_data: a,
                            filename: an,
                        },
                        FunctionOutputContent::InputFile {
                            file_data: b,
                            filename: bn,
                        },
                    ) => a == &**b && an.as_deref() == bn.as_deref(),
                    (
                        ToolOutputContent::EncryptedContent {
                            encrypted_content: a,
                        },
                        FunctionOutputContent::EncryptedContent {
                            encrypted_content: b,
                        },
                    ) => a == &**b,
                    _ => false,
                })
        }
        _ => false,
    }
}

fn restored_output(primary: &FunctionOutputBody) -> Option<ToolOutputBody> {
    match primary {
        FunctionOutputBody::Text(t) => Some(ToolOutputBody::Text(t.to_string())),
        FunctionOutputBody::Content(c) => c
            .iter()
            .map(|part| match part {
                FunctionOutputContent::InputText { text } => Some(ToolOutputContent::InputText {
                    text: text.to_string(),
                }),
                FunctionOutputContent::InputAudio { audio_url } => {
                    Some(ToolOutputContent::InputAudio {
                        audio_url: audio_url.to_string(),
                    })
                }
                FunctionOutputContent::InputFile {
                    file_data,
                    filename,
                } => Some(ToolOutputContent::InputFile {
                    file_data: file_data.to_string(),
                    filename: filename.as_deref().map(str::to_owned),
                }),
                FunctionOutputContent::EncryptedContent { encrypted_content } => {
                    Some(ToolOutputContent::EncryptedContent {
                        encrypted_content: encrypted_content.to_string(),
                    })
                }
                FunctionOutputContent::InputImage { .. }
                | FunctionOutputContent::InputImageFile { .. } => None,
            })
            .collect::<Option<Vec<_>>>()
            .map(ToolOutputBody::Content),
    }
}

struct LoggedResult {
    result: ToolOutputBody,
    structured_result: Value,
    metadata: bool,
    original_bytes: usize,
}

#[allow(clippy::too_many_arguments)]
fn emit_tool_result_event(
    events: &EventSink,
    call_id: &str,
    tool: &str,
    status: &'static str,
    duration_ns: u64,
    started_after_ns: Option<u64>,
    output: &ToolOutputBody,
    structured_result: &Value,
    metadata: Option<&RawValue>,
    cell: Option<&CodeModeCell>,
    base_truncated: bool,
    logged: Option<&LoggedResult>,
) -> std::result::Result<(), crate::client::events::EventError> {
    events.emit(
        AgentEventKind::ToolResult,
        ToolResultEvent {
            call_id,
            tool,
            status,
            duration_ns,
            started_after_ns,
            result: logged.map_or(output, |l| &l.result),
            structured_result: logged.map_or(structured_result, |l| &l.structured_result),
            metadata: match logged {
                Some(l) if !l.metadata => None,
                _ => metadata,
            },
            cell,
            truncated: base_truncated || logged.is_some(),
            original_bytes: logged.map(|l| l.original_bytes),
        },
    )
}

pub(super) struct NestedToolEventObserver<'a> {
    events: &'a EventSink,
    tool_call_indices: &'a BTreeMap<Box<str>, u32>,
    progress: &'a Swap<ActiveToolProgress>,
    fallback_call_index: u32,
    parent_call_id: &'a str,
    error: Option<NanocodeError>,
}

impl NestedToolEventObserver<'_> {
    fn event_context(&self, nested_call_id: &str) -> (String, u32) {
        let embedded = nested_call_id.rsplit_once("/code-").map(|(p, _)| p);
        let parent = embedded.unwrap_or(self.parent_call_id);
        let call_id = embedded.map_or_else(
            || format!("{}/{nested_call_id}", self.parent_call_id),
            |_| nested_call_id.to_owned(),
        );
        let call_index = self
            .tool_call_indices
            .get(parent)
            .copied()
            .unwrap_or(self.fallback_call_index);
        (call_id, call_index)
    }
}

impl CodeModeObserver for NestedToolEventObserver<'_> {
    fn update(&mut self, update: CodeModeUpdate<'_>) {
        if self.error.is_some() {
            return;
        }
        let result = match update {
            CodeModeUpdate::NestedCallStarted {
                call_id,
                name,
                input,
            } => {
                let started_at = Instant::now();
                let (call_id, call_index) = self.event_context(call_id);
                let logged = preview::shortened(input);
                let res = self.events.emit(
                    AgentEventKind::ToolCall,
                    ToolCallEvent {
                        call_id: &call_id,
                        tool: name,
                        arguments: logged.as_ref().map_or(input, |(args, _)| args),
                        model_call_index: call_index,
                        parent_call_id: Some(
                            call_id
                                .rsplit_once("/code-")
                                .map_or(self.parent_call_id, |(p, _)| p),
                        ),
                        truncated: logged.is_some(),
                        original_bytes: logged.as_ref().map(|(_, b)| *b),
                    },
                );
                if res.is_ok() {
                    let entry = (call_id, name.to_owned(), started_at);
                    self.progress.rcu(|p| {
                        let mut p = ActiveToolProgress::clone(p);
                        p.nested_tool_calls += 1;
                        p.active_nested.push(entry.clone());
                        p
                    });
                }
                res
            }
            CodeModeUpdate::NestedCallCompleted(call) => {
                let (call_id, _) = self.event_context(&call.call_id);
                self.progress.rcu(|p| {
                    let mut p = ActiveToolProgress::clone(p);
                    if let Some(i) = p.active_nested.iter().position(|(id, _, _)| *id == call_id) {
                        p.active_nested.remove(i);
                    }
                    p
                });
                let logged = logged_nested_result(call);
                emit_tool_result_event(
                    self.events,
                    &call_id,
                    &call.name,
                    status(call.success),
                    call.duration_ns,
                    Some(call.started_after_ns),
                    &call.output,
                    &call.structured_result,
                    call.metadata.as_deref(),
                    None,
                    false,
                    logged.as_ref(),
                )
            }
            CodeModeUpdate::Notification(n) => self.events.emit(
                AgentEventKind::ToolNotification,
                json!({ "call_id": n.call_id, "text": n.text }),
            ),
        };
        if let Err(error) = result {
            self.error = Some(error.into());
        }
    }
}

fn output_prefix(output: &ToolOutputBody, bytes: usize) -> ToolOutputBody {
    match output {
        ToolOutputBody::Text(text) => {
            ToolOutputBody::Text(preview::utf8_prefix(text, bytes).to_owned())
        }
        ToolOutputBody::Content(content) => {
            let mut budget = bytes;
            ToolOutputBody::Content(
                content
                    .iter()
                    .map(|item| match item {
                        ToolOutputContent::InputText { text } => {
                            let kept = preview::utf8_prefix(text, budget);
                            budget -= kept.len();
                            ToolOutputContent::InputText {
                                text: kept.to_owned(),
                            }
                        }
                        item => item.clone(),
                    })
                    .collect(),
            )
        }
    }
}

fn logged_nested_result(call: &NestedToolCall) -> Option<LoggedResult> {
    let s = &call.structured_result;
    let s_len = preview::encoded_len(s);
    let (out_bytes, dup) = match &call.output {
        ToolOutputBody::Text(t) => (
            t.len(),
            s.as_str() == Some(t.as_str())
                || (t.len() == s_len && serde_json::from_str::<Value>(t).ok().as_ref() == Some(s)),
        ),
        ToolOutputBody::Content(c) => {
            let bytes = serde_json::to_string(c).map_or(0, |t| t.len());
            (bytes, bytes == s_len)
        }
    };
    let meta_bytes = call.metadata.as_deref().map_or(0, |r| r.get().len());
    let original_bytes = out_bytes + if dup { 0 } else { s_len } + meta_bytes;
    (original_bytes > preview::RESULT_BYTES).then(|| LoggedResult {
        result: output_prefix(&call.output, preview::PREVIEW_BYTES),
        structured_result: preview::image_reference(s),
        metadata: meta_bytes <= preview::METADATA_BYTES,
        original_bytes,
    })
}

pub(super) const fn tool_output_tokens(model: Model, custom: Option<usize>) -> usize {
    match (model, custom) {
        (Model::Custom(_), Some(tokens)) => tokens,
        _ => model.tool_output_token_budget(),
    }
}

pub(super) const fn history_tool_output_tokens(model: Model, budget: usize) -> usize {
    use crate::client::session::{TOOL_OUTPUT_TOKEN_LIMIT, with_serialization_allowance};
    if model.truncates_tool_output_by_bytes() {
        with_serialization_allowance(budget)
    } else {
        TOOL_OUTPUT_TOKEN_LIMIT
    }
}

fn visible_output(output: &ToolOutputBody, token_limit: usize) -> Option<ToolOutputBody> {
    use crate::client::session::truncate_middle_with_token_budget;
    match output {
        ToolOutputBody::Text(text) => (text.len().div_ceil(4) > token_limit)
            .then(|| ToolOutputBody::Text(truncate_middle_with_token_budget(text, token_limit))),
        ToolOutputBody::Content(content) => {
            let (mut remaining, mut omitted, mut changed) = (token_limit, 0_usize, false);
            let mut visible = Vec::with_capacity(content.len());
            for item in content {
                match item {
                    ToolOutputContent::InputText { text } => {
                        if remaining == 0 {
                            omitted += 1;
                            continue;
                        }
                        let tokens = text.len().div_ceil(4);
                        if tokens <= remaining {
                            remaining -= tokens;
                            visible.push(item.clone());
                            continue;
                        }
                        changed = true;
                        let kept = truncate_middle_with_token_budget(text, remaining);
                        if kept.is_empty() {
                            omitted += 1;
                        } else {
                            visible.push(ToolOutputContent::InputText { text: kept });
                        }
                        remaining = 0;
                    }
                    ToolOutputContent::InputAudio { .. } => changed = true,
                    item => visible.push(item.clone()),
                }
            }
            if omitted > 0 {
                visible.push(ToolOutputContent::InputText {
                    text: format!("[omitted {omitted} text items ...]"),
                });
            }
            (changed || omitted > 0).then_some(ToolOutputBody::Content(visible))
        }
    }
}

fn logged_top_level_result(
    completed: &CompletedToolCall,
    token_limit: usize,
) -> Option<LoggedResult> {
    let visible = visible_output(&completed.output, token_limit);
    let text_bytes: usize = match &completed.output {
        ToolOutputBody::Text(text) => text.len(),
        ToolOutputBody::Content(c) => c
            .iter()
            .map(|i| match i {
                ToolOutputContent::InputText { text } => text.len(),
                _ => 0,
            })
            .sum(),
    };
    let s_bytes = preview::encoded_len(&completed.structured_result);
    let m_bytes = completed.metadata.as_deref().map_or(0, |r| r.get().len());
    if visible.is_none() && s_bytes <= preview::RESULT_BYTES && m_bytes <= preview::RESULT_BYTES {
        return None;
    }
    Some(LoggedResult {
        result: visible.unwrap_or_else(|| completed.output.clone()),
        structured_result: if s_bytes > preview::RESULT_BYTES {
            preview::image_reference(&completed.structured_result)
        } else {
            completed.structured_result.clone()
        },
        metadata: m_bytes <= preview::RESULT_BYTES,
        original_bytes: text_bytes + s_bytes + m_bytes,
    })
}

pub(super) struct DetachedNestedToolEvents {
    events: EventSink,
    tool_call_indices: BTreeMap<Box<str>, u32>,
    progress: Swap<ActiveToolProgress>,
    parent_call_id: String,
}

impl DetachedNestedToolEvents {
    pub(super) fn new(
        events: EventSink,
        tool_call_indices: BTreeMap<Box<str>, u32>,
        parent_call_id: &str,
    ) -> Self {
        Self {
            events,
            tool_call_indices,
            progress: Swap::default(),
            parent_call_id: parent_call_id.to_owned(),
        }
    }
}

impl CodeModeObserver for DetachedNestedToolEvents {
    fn update(&mut self, update: CodeModeUpdate<'_>) {
        let mut observer = NestedToolEventObserver {
            events: &self.events,
            tool_call_indices: &self.tool_call_indices,
            progress: &self.progress,
            fallback_call_index: self
                .tool_call_indices
                .get(self.parent_call_id.as_str())
                .copied()
                .unwrap_or_default(),
            parent_call_id: &self.parent_call_id,
            error: None,
        };
        observer.update(update);
        if let Some(error) = observer.error {
            nanocode_trace::debug!(%error, "detached Code Mode update was not emitted");
        }
    }
}

pub(super) struct TurnTeardownEvents<'a> {
    events: &'a EventSink,
    tool_call_indices: &'a BTreeMap<Box<str>, u32>,
    active: Vec<Arc<Swap<ActiveToolProgress>>>,
    progress: Swap<ActiveToolProgress>,
    pub(super) terminated: Vec<(String, String)>,
}

impl<'a> TurnTeardownEvents<'a> {
    pub(super) fn new(
        events: &'a EventSink,
        tool_call_indices: &'a BTreeMap<Box<str>, u32>,
        active: &[ActiveToolCall],
    ) -> Self {
        Self {
            events,
            tool_call_indices,
            active: active.iter().map(|c| c.progress.clone()).collect(),
            progress: Swap::default(),
            terminated: Vec::new(),
        }
    }
}

impl CodeModeObserver for TurnTeardownEvents<'_> {
    fn cell_terminated(&mut self, origin_call_id: &str, output: &str) {
        self.terminated
            .push((origin_call_id.to_owned(), output.to_owned()));
    }

    fn update(&mut self, update: CodeModeUpdate<'_>) {
        let mut observer = NestedToolEventObserver {
            events: self.events,
            tool_call_indices: self.tool_call_indices,
            progress: &self.progress,
            fallback_call_index: 0,
            parent_call_id: "",
            error: None,
        };
        if let CodeModeUpdate::NestedCallCompleted(call) = &update {
            let (call_id, _) = observer.event_context(&call.call_id);
            if self.active.iter().any(|p| {
                p.load()
                    .active_nested
                    .iter()
                    .any(|(id, _, _)| *id == call_id)
            }) {
                return;
            }
        }
        observer.update(update);
        if let Some(error) = observer.error {
            nanocode_trace::debug!(%error, "terminated Code Mode update was not emitted");
        }
    }
}

fn deadline_cap(deadline: Deadline, call: &CodeCall) -> Cap<String> {
    if call.namespace.is_some() {
        return Cap::Unchanged;
    }
    let field = match (call.kind, call.name.as_str()) {
        (CodeCallKind::Custom, "exec") => return deadline.cap_source(&call.input),
        (CodeCallKind::Function, "exec" | "exec_command" | "job_wait" | "wait" | "write_stdin") => {
            "yield_time_ms"
        }
        _ => return Cap::Unchanged,
    };
    let Ok(input) = serde_json::from_str::<Value>(&call.input) else {
        return Cap::Unchanged;
    };
    let cap = match nanocode_code_mode::code_mode_spec::json_wrapper_key(&call.input) {
        Some(key) if call.name == "exec" && input.get(field).is_none() => {
            let Some(code) = input.get(key).and_then(Value::as_str) else {
                return Cap::Unchanged;
            };
            match deadline.cap_source(code) {
                Cap::Capped {
                    input: code,
                    notice,
                } => {
                    let mut input = input.clone();
                    input[key] = code.into();
                    Cap::Capped { input, notice }
                }
                Cap::Expired(t) => Cap::Expired(t),
                Cap::Unchanged => Cap::Unchanged,
            }
        }
        _ => deadline.cap(field, &input),
    };
    match cap {
        Cap::Capped { input, notice } => Cap::Capped {
            input: input.to_string(),
            notice,
        },
        Cap::Expired(t) => Cap::Expired(t),
        Cap::Unchanged => Cap::Unchanged,
    }
}

pub(super) fn tool_output(
    kind: CodeCallKind,
    call_id: String,
    output: &ToolOutputBody,
) -> ResponseItem {
    match kind {
        CodeCallKind::Custom => custom_tool_output(call_id, output.clone()),
        CodeCallKind::Function => function_tool_output(call_id, output.clone()),
        CodeCallKind::ToolSearch => tool_search_output(call_id, Vec::new()),
    }
}

fn with_notice(
    mut completed: CompletedToolCall,
    kind: CodeCallKind,
    notice: &str,
) -> CompletedToolCall {
    match &mut completed.output {
        ToolOutputBody::Text(text) => {
            text.push_str("\n\n");
            text.push_str(notice);
        }
        ToolOutputBody::Content(content) => {
            content.push(ToolOutputContent::InputText {
                text: notice.to_owned(),
            });
        }
    }
    if let Some(item) = completed.response_items.first_mut() {
        *item = tool_output(kind, completed.call_id.clone(), &completed.output);
    }
    completed
}

fn interrupted_tool_host(error: nanocode_code_mode::embedded::CodeModeHostError) -> NanocodeError {
    NanocodeError::execution_policy_with_disposition(
        "tool host interrupted",
        crate::ExecutionPolicyDisposition::Reopen,
        error,
    )
}

fn code_cell(call: &CodeCall) -> bool {
    call.namespace.is_none() && call.name == "exec"
}

fn failed_tool_call(
    kind: CodeCallKind,
    call_id: String,
    tool: String,
    output: ToolOutputBody,
    structured_result: Option<Value>,
    duration_ns: u64,
    work_duration_ns: u64,
    item: Option<ResponseItem>,
) -> CompletedToolCall {
    let structured_result = structured_result.unwrap_or_else(|| output.structured_result());
    let response_item = item.unwrap_or_else(|| tool_output(kind, call_id.clone(), &output));
    CompletedToolCall {
        cell: None,
        call_id,
        tool,
        success: false,
        duration_ns,
        work_duration_ns,
        output,
        structured_result,
        metadata: None,
        response_items: vec![response_item],
        truncated: false,
    }
}

fn interrupted_tool_call(kind: CodeCallKind, call_id: &str, name: &str) -> CompletedToolCall {
    failed_tool_call(
        kind,
        call_id.to_owned(),
        name.to_owned(),
        ToolOutputBody::Text(crate::model::UNKNOWN_OUTCOME.into()),
        Some(json!({"outcome": "unknown", "outcome_unknown": true})),
        0,
        0,
        None,
    )
}

struct ToolBatch {
    events: EventSink,
    tool_call_indices: BTreeMap<Box<str>, u32>,
    session_id: String,
    turn_id: String,
    model: Model,
    output_tokens: usize,
    call_index: u32,
    host_context: Option<Arc<str>>,
    before_tool_call: Option<Arc<dyn crate::execution::BeforeToolCall>>,
    deadline: Option<Deadline>,
    instruction_revision: Option<u64>,
    execution_steps: Option<ExecutionSteps>,
    images: ImageHistory,
    history: Option<Arc<SharedHistory>>,
    timing: nanocode_durability::ResultTiming,
}

impl ToolBatch {
    fn context<'a>(&'a self, call_id: &'a str, tokens: usize) -> ToolContext<'a> {
        ToolContext::new(self.model.as_str(), &self.session_id, call_id, &[], tokens)
            .with_instruction_revision(self.instruction_revision)
            .with_host_context(self.host_context.as_deref())
            .with_turn_id(Some(&self.turn_id))
    }

    async fn execute_call(
        &self,
        tools: &ToolRuntime,
        call: CodeCall,
        active: &ActiveToolCall,
        recover: bool,
    ) -> Result<CompletedToolCall> {
        let qualified = qualified_tool_name(&call);
        let refused = match (
            unsupported_tool_message(tools, &call),
            self.before_tool_call.as_deref(),
        ) {
            (None, Some(hook)) if !recover && !matches!(call.kind, CodeCallKind::ToolSearch) => {
                let req = crate::execution::ToolCallRequest {
                    session_id: self.session_id.clone(),
                    turn_id: self.turn_id.clone(),
                    call_id: call.call_id.clone(),
                    name: qualified.clone(),
                    input: call.input.clone(),
                };
                match hook.before(req).await {
                    Ok(crate::execution::ToolCallDecision::Allow) => None,
                    Ok(crate::execution::ToolCallDecision::Deny(reason)) => Some(format!(
                        "Tool blocked by host: {reason}; tool was not executed"
                    )),
                    Err(e) => Some(format!(
                        "PreToolUse hook failed: {e}; tool was not executed"
                    )),
                }
            }
            (refused, _) => refused,
        };
        if let Some(message) = refused {
            let output = ToolOutputBody::Text(message);
            record_tool_span_terminal(&active.span, "failed", "ERROR", 0, &output);
            return Ok(failed_tool_call(
                call.kind,
                call.call_id,
                qualified,
                output,
                None,
                0,
                0,
                None,
            ));
        }

        let code_mode_entrypoint =
            code_cell(&call) || (call.namespace.is_none() && call.name == "wait");
        if !code_mode_entrypoint
            && matches!(call.kind, CodeCallKind::Function | CodeCallKind::Custom)
        {
            let context = self.context(&call.call_id, self.output_tokens);
            let mut execution = if recover {
                let Some(recovered) = tools.recover_tool(&qualified, context).await else {
                    return Ok(interrupted_tool_call(call.kind, &call.call_id, &qualified));
                };
                recovered
            } else if tools.is_code_only() {
                ToolOutput::error(
                    "This tool requires Code Mode; no direct handler was invoked. Reconcile any prior recovered effect before calling it through tools inside exec.",
                )
            } else {
                match call.kind {
                    CodeCallKind::Function => match RawValue::from_string(call.input.clone()) {
                        Ok(input) => tools
                            .execute_tool(&qualified, ToolInput::Function(input), context)
                            .instrument(active.span.clone())
                            .await
                            .map_err(interrupted_tool_host)?,
                        Err(e) => {
                            ToolOutput::error(format!("failed to parse function arguments: {e}"))
                        }
                    },
                    CodeCallKind::Custom => tools
                        .execute_tool(&qualified, ToolInput::Freeform(call.input.clone()), context)
                        .instrument(active.span.clone())
                        .await
                        .map_err(interrupted_tool_host)?,
                    CodeCallKind::ToolSearch => unreachable!(),
                }
            };
            self.images
                .prepare_output_images(&mut execution.output)
                .await
                .map_err(nanocode_durability::agent_store_error)?;
            let structured_result = execution.take_structured_result();
            let duration_ns = elapsed_ns(active.started_at);
            record_tool_span_terminal(
                &active.span,
                status(execution.success),
                otel_status(execution.success),
                duration_ns,
                &execution.output,
            );
            let item = tool_output(call.kind, call.call_id.clone(), &execution.output);
            return Ok(CompletedToolCall {
                cell: None,
                call_id: call.call_id,
                tool: qualified,
                success: execution.success,
                duration_ns,
                work_duration_ns: 0,
                output: execution.output,
                structured_result,
                metadata: execution.metadata,
                response_items: vec![item],
                truncated: false,
            });
        }

        if matches!(call.kind, CodeCallKind::ToolSearch) {
            let mut context = self.context(&call.call_id, DEFAULT_TOOL_OUTPUT_TOKENS);
            if let Some(history) = &self.history {
                context = context.with_shared_history(history);
            }
            let execution = if tools.is_code_only() {
                ToolOutput::error(
                    "Tool discovery requires Code Mode; call tools.tool_search inside exec. No direct discovery was executed.",
                )
            } else {
                match RawValue::from_string(call.input.clone()) {
                    Ok(input) => tools
                        .execute_tool("tool_search", ToolInput::Function(input), context)
                        .instrument(active.span.clone())
                        .await
                        .map_err(interrupted_tool_host)?,
                    Err(e) => {
                        ToolOutput::error(format!("failed to encode tool_search arguments: {e}"))
                    }
                }
            };
            let duration_ns = elapsed_ns(active.started_at);
            record_tool_span_terminal(
                &active.span,
                status(execution.success),
                otel_status(execution.success),
                duration_ns,
                &execution.output,
            );
            let structured_result = execution.structured_result();
            let found = match &structured_result {
                Value::Array(tools) if execution.success => tools.clone(),
                _ => Vec::new(),
            };
            return Ok(CompletedToolCall {
                cell: None,
                call_id: call.call_id.clone(),
                tool: qualified,
                success: execution.success,
                duration_ns,
                work_duration_ns: 0,
                response_items: vec![tool_search_output(call.call_id, found)],
                output: execution.output,
                structured_result,
                metadata: execution.metadata,
                truncated: false,
            });
        }

        let context = self.context(&call.call_id, DEFAULT_TOOL_OUTPUT_TOKENS);
        let recovered = if recover {
            match tools
                .recover_code(context)
                .instrument(active.span.clone())
                .await
            {
                Err(e) if e.is_unsent() => None,
                found => Some(found.unwrap_or(None)),
            }
        } else {
            None
        };
        let owned = if recovered.is_none() && call.name == "exec" {
            let history = self
                .history
                .clone()
                .ok_or(NanocodeError::MalformedResponse {
                    detail: "exec call did not have an owned history snapshot",
                })?;
            Some(
                OwnedToolContext::new(
                    self.model.as_str(),
                    &self.session_id,
                    &call.call_id,
                    Arc::default(),
                    DEFAULT_TOOL_OUTPUT_TOKENS,
                )
                .with_history(history)
                .with_instruction_revision(self.instruction_revision)
                .with_host_context(self.host_context.clone())
                .with_turn_id(Some(Arc::from(self.turn_id.as_str()))),
            )
        } else {
            None
        };
        let mut observer = NestedToolEventObserver {
            events: &self.events,
            tool_call_indices: &self.tool_call_indices,
            progress: &active.progress,
            fallback_call_index: self.call_index,
            parent_call_id: &call.call_id,
            error: None,
        };
        let execution: Option<CodeModeExecution> = if let Some(recovered) = recovered {
            for nested in recovered.iter().flat_map(|e| &e.nested_calls) {
                observer.update(CodeModeUpdate::NestedCallStarted {
                    call_id: &nested.call_id,
                    name: &nested.name,
                    input: &nested.input,
                });
                observer.update(CodeModeUpdate::NestedCallCompleted(nested));
            }
            recovered
        } else if let Some(owned) = owned {
            Some(
                tools
                    .execute_code_owned_with_updates(&call.input, owned, &mut observer)
                    .instrument(active.span.clone())
                    .await
                    .map_err(interrupted_tool_host)?,
            )
        } else {
            Some(
                tools
                    .wait_for_code_with_updates(&call.input, context, &mut observer)
                    .instrument(active.span.clone())
                    .await
                    .map_err(interrupted_tool_host)?,
            )
        };
        let Some(mut execution) = execution else {
            return Ok(interrupted_tool_call(call.kind, &call.call_id, &qualified));
        };
        if let Some(error) = observer.error.take() {
            return Err(error);
        }
        self.images
            .prepare_output_images(&mut execution.output)
            .await
            .map_err(nanocode_durability::agent_store_error)?;
        let structured_result = execution.output.structured_result();
        let duration_ns = elapsed_ns(active.started_at);
        record_tool_span_terminal(
            &active.span,
            status(execution.success),
            otel_status(execution.success),
            duration_ns,
            &execution.output,
        );
        let calls: Vec<Value> = execution
            .nested_calls
            .into_iter()
            .map(|n| {
                json!({
                    "call_id": n.call_id,
                    "name": n.name,
                    "input": n.input,
                    "output": n.output,
                    "structured_result": n.structured_result,
                    "metadata": n.metadata,
                    "success": n.success,
                    "started_after_ns": n.started_after_ns,
                    "duration_ns": n.duration_ns,
                })
            })
            .collect();
        let mut code = json!({
            "calls": calls,
            "origin_call_id": execution.cell.as_ref().map_or(call.call_id.as_str(), |c| c.origin_call_id.as_str()),
            "running": execution.cell.as_ref().is_some_and(|c| c.running),
        });
        if execution.truncated {
            code["truncated"] = Value::Bool(true);
        }
        let metadata = serde_json::value::to_raw_value(&json!({ "_nanocode_code": code })).ok();
        let mut outputs = Vec::with_capacity(execution.notifications.len() + 1);
        outputs.push(tool_output(
            call.kind,
            call.call_id.clone(),
            &execution.output,
        ));
        outputs.extend(
            execution
                .notifications
                .into_iter()
                .map(|n| custom_tool_notification(n.call_id, n.text)),
        );
        Ok(CompletedToolCall {
            cell: execution.cell,
            call_id: call.call_id,
            tool: qualified,
            success: execution.success,
            duration_ns,
            work_duration_ns: 0,
            output: execution.output,
            structured_result,
            metadata,
            response_items: outputs,
            truncated: execution.truncated,
        })
    }
}

impl ModelRun {
    pub(super) async fn execute_model_tools(
        &mut self,
        tools: &ToolRuntime,
        conversation: &mut ConversationState,
        call_index: u32,
        calls: Vec<CodeCall>,
        history: Option<Arc<SharedHistory>>,
        turn_id: String,
    ) -> Result<()> {
        self.x.active_tool_batch_started_at = Some(Instant::now());
        let mut prepared = Vec::with_capacity(calls.len());
        for call in calls {
            let active = self.prepare_model_tool_call(call_index, &call)?;
            prepared.push((call, active));
        }
        let output_tokens = tool_output_tokens(self.model, self.config.custom_tool_output_tokens);
        let history_tokens = history_tool_output_tokens(self.model, output_tokens);
        conversation
            .managed
            .set_tool_output_token_limit(history_tokens);
        let batch = Arc::new(ToolBatch {
            events: self.events.clone(),
            tool_call_indices: self.tool_call_indices.clone(),
            session_id: self.events.request_id().to_owned(),
            turn_id,
            model: self.model,
            output_tokens,
            call_index,
            host_context: self.host_context.clone(),
            before_tool_call: self.x.before_tool_call.clone(),
            deadline: self
                .x
                .deadline
                .as_ref()
                .map(nanocode_tool_host::deadline::Reminders::deadline),
            instruction_revision: self.x.instruction_revision,
            execution_steps: self.execution_steps.clone(),
            images: self.x.images.clone(),
            history,
            timing: nanocode_durability::ResultTiming::of_batch(prepared.len()),
        });
        let mut executions = prepared
            .into_iter()
            .map(|(mut call, active)| {
                let batch = Arc::clone(&batch);
                async move {
                    let step_id = format!("tool-{}-{}", batch.call_index, call.call_id);
                    let step = match &batch.execution_steps {
                        Some(steps) => {
                            steps
                                .begin::<_, CompletedToolCall>(&step_id, "tool_call", &call)
                                .await?
                        }
                        None => ExecutionStep::Execute,
                    };
                    let (mut completed, persist) = match step {
                        ExecutionStep::Replay(mut output) => {
                            prepare_output_images(&mut output.output).await;
                            nanocode_code_mode::image::prepare_history_images(
                                &mut output.response_items,
                            );
                            (output, false)
                        }
                        ExecutionStep::Interrupted
                            if matches!(call.kind, CodeCallKind::ToolSearch) =>
                        {
                            let mut output =
                                interrupted_tool_call(active.kind, &active.call_id, &active.name);
                            prepare_output_images(&mut output.output).await;
                            nanocode_code_mode::image::prepare_history_images(
                                &mut output.response_items,
                            );
                            (output, true)
                        }
                        step => {
                            let recover = matches!(step, ExecutionStep::Interrupted);
                            let notice = match batch.deadline.filter(|_| !recover) {
                                Some(d) => match deadline_cap(d, &call) {
                                    Cap::Capped { input, notice } => {
                                        call.input = input;
                                        Ok(Some(notice))
                                    }
                                    Cap::Expired(text) => Err(text),
                                    Cap::Unchanged => Ok(None),
                                },
                                None => Ok(None),
                            };
                            let settled = match &batch.execution_steps {
                                Some(steps) if recover => {
                                    super::facts::settled_output(steps, &call.call_id).await?
                                }
                                _ => None,
                            };
                            let completed = match (settled, notice) {
                                (Some(item), _) => {
                                    let mut c = interrupted_tool_call(
                                        active.kind,
                                        &active.call_id,
                                        &active.name,
                                    );
                                    c.response_items = vec![item];
                                    c
                                }
                                (None, Err(text)) => {
                                    let output = ToolOutputBody::Text(text);
                                    record_tool_span_terminal(
                                        &active.span,
                                        "failed",
                                        "ERROR",
                                        0,
                                        &output,
                                    );
                                    failed_tool_call(
                                        active.kind,
                                        active.call_id.clone(),
                                        active.name.clone(),
                                        output,
                                        None,
                                        0,
                                        0,
                                        None,
                                    )
                                }
                                (None, Ok(notice)) => {
                                    if !recover && let Some(steps) = &batch.execution_steps {
                                        super::facts::fact_intent(
                                            steps,
                                            &call.call_id,
                                            &qualified_tool_name(&call),
                                            code_cell(&call),
                                        )
                                        .await?;
                                    }
                                    let dispatch = async {
                                        active
                                            .execution_started_at
                                            .store(Some(Arc::new(Instant::now())));
                                        batch.execute_call(tools, call, &active, recover).await
                                    };
                                    let res = match AssertUnwindSafe(dispatch).catch_unwind().await
                                    {
                                        Ok(res) => res?,
                                        Err(payload) => Self::panicked_tool_call(&active, payload),
                                    };
                                    match notice {
                                        Some(notice) => with_notice(res, active.kind, &notice),
                                        None => res,
                                    }
                                }
                            };
                            (completed, true)
                        }
                    };
                    if persist {
                        if let Some(steps) = &batch.execution_steps {
                            super::facts::fact_result(steps, &completed).await?;
                            if matches!(active.kind, CodeCallKind::ToolSearch)
                                || completed.response_items.len() > 1
                            {
                                super::facts::fact_rendered(
                                    steps,
                                    &completed.call_id,
                                    &completed.response_items,
                                )
                                .await?;
                            }
                        }
                        completed.work_duration_ns = Self::completed_tool_work_duration(&active);
                        match (&batch.execution_steps, batch.timing) {
                            (Some(steps), nanocode_durability::ResultTiming::NextCommit) => {
                                steps.complete_deferred(&step_id, &completed).await?;
                            }
                            (Some(steps), nanocode_durability::ResultTiming::Now) => {
                                steps.complete(&step_id, &completed).await?;
                            }
                            (None, _) => {}
                        }
                    }
                    let logged = logged_top_level_result(
                        &completed,
                        history_tool_output_tokens(batch.model, batch.output_tokens),
                    );
                    emit_tool_result_event(
                        &batch.events,
                        &completed.call_id,
                        &completed.tool,
                        status(completed.success),
                        completed.duration_ns,
                        None,
                        &completed.output,
                        &completed.structured_result,
                        completed.metadata.as_deref(),
                        completed.cell.as_ref(),
                        completed.truncated,
                        logged.as_ref(),
                    )?;
                    drop(active.completion.put(completed));
                    Ok::<_, NanocodeError>(active)
                }
            })
            .collect::<FuturesOrdered<_>>();
        while let Some(active) = executions.next().await {
            let active = active?;
            let completed = active
                .completion
                .take()
                .ok_or(NanocodeError::InvalidAttemptState {
                    detail: "completed tool call did not retain its output",
                })?;
            let idx = self
                .active_tool_calls
                .iter()
                .position(|c| Arc::ptr_eq(&c.completion, &active.completion))
                .ok_or(NanocodeError::InvalidAttemptState {
                    detail: "completed tool call was not active",
                })?;
            self.active_tool_calls.remove(idx);
            let call_id = completed.call_id.clone();
            let items = self.finish_completed_tool_call(completed, &active.progress)?;
            conversation.managed.append(super::facts::named_outputs(
                &call_id,
                history_tokens,
                items,
            ));
        }
        self.finish_active_tool_batch_wall();
        Ok(())
    }

    fn prepare_model_tool_call(
        &mut self,
        call_index: u32,
        call: &CodeCall,
    ) -> Result<ActiveToolCall> {
        self.tool_call_indices
            .insert(call.call_id.clone().into_boxed_str(), call_index);
        let qualified = qualified_tool_name(call);
        let arguments = if call.name == "exec" {
            ToolCallArguments::Text(&call.input)
        } else {
            serde_json::from_str::<&RawValue>(&call.input)
                .map_or(ToolCallArguments::Text(&call.input), ToolCallArguments::Raw)
        };
        self.events.emit(
            AgentEventKind::ToolCall,
            ToolCallEvent {
                call_id: &call.call_id,
                tool: &qualified,
                arguments,
                model_call_index: call_index,
                parent_call_id: None,
                truncated: false,
                original_bytes: None,
            },
        )?;
        self.stats.tool_calls += 1;
        let span = model_tool_span(&self.provider_session_id, call, call_index);
        record_span_content(&span, "tool.arguments", &call.input);
        let active = ActiveToolCall {
            call_id: call.call_id.clone(),
            name: qualified,
            kind: call.kind,
            started_at: Instant::now(),
            shell_abort_format: call.namespace.is_none()
                && matches!(call.name.as_str(), "shell_command" | "unified_exec"),
            completion: Arc::default(),
            progress: Arc::default(),
            execution_started_at: Arc::default(),
            span,
        };
        self.active_tool_calls.push(active.clone());
        Ok(active)
    }

    pub(super) fn finish_completed_tool_call(
        &mut self,
        completed: CompletedToolCall,
        progress: &Swap<ActiveToolProgress>,
    ) -> Result<Vec<ResponseItem>> {
        if !completed
            .cell
            .as_ref()
            .is_some_and(|c| c.running && c.origin_call_id == completed.call_id)
        {
            self.tool_call_indices.remove(completed.call_id.as_str());
        }
        if let Some(cell) = &completed.cell
            && !cell.running
        {
            self.tool_call_indices.remove(cell.origin_call_id.as_str());
        }
        self.stats.tool_work_duration_ns += completed.work_duration_ns;
        let _ = self.finish_active_tool_progress(progress);
        Ok(completed.response_items)
    }

    pub(super) fn finish_active_tool_progress(
        &mut self,
        progress: &Swap<ActiveToolProgress>,
    ) -> Vec<(String, String, Instant)> {
        let progress = Arc::unwrap_or_clone(progress.swap(Arc::default()));
        self.stats.tool_calls += progress.nested_tool_calls;
        progress.active_nested
    }

    fn completed_tool_work_duration(active: &ActiveToolCall) -> u64 {
        active
            .execution_started_at
            .load()
            .as_ref()
            .map_or(0, |s| elapsed_ns(**s))
    }

    pub(super) fn finish_cancelled_tool_work(&mut self, active: &ActiveToolCall) {
        if let Some(started_at) = active.execution_started_at.swap(None) {
            self.stats.tool_work_duration_ns += elapsed_ns(*started_at);
        }
    }

    pub(super) fn finish_active_tool_batch_wall(&mut self) {
        if let Some(started_at) = self.x.active_tool_batch_started_at.take() {
            self.stats.tool_wall_duration_ns += elapsed_ns(started_at);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_cancelled_tool_result(
        &self,
        call_id: &str,
        tool: &str,
        started_at: Instant,
        started_after_ns: Option<u64>,
        shell_abort_format: bool,
        span: Option<&nanocode_trace::Span>,
        partial_output: Option<&str>,
    ) -> Result<ToolOutputBody> {
        let duration_ns = elapsed_ns(started_at);
        let secs = started_at.elapsed().as_secs_f64();
        let mut text = if shell_abort_format {
            format!("Wall time: {secs:.1} seconds\naborted by user")
        } else {
            format!("aborted by user after {:.1}s", secs.max(0.1))
        };
        if let Some(partial) = partial_output {
            text.push_str("; output before it stopped:\n");
            text.push_str(partial);
        }
        let output = ToolOutputBody::Text(text);
        let structured_result = output.structured_result();
        if let Some(span) = span {
            record_tool_span_terminal(span, "cancelled", "ERROR", duration_ns, &output);
        }
        emit_tool_result_event(
            &self.events,
            call_id,
            tool,
            "cancelled",
            duration_ns,
            started_after_ns,
            &output,
            &structured_result,
            None,
            None,
            false,
            None,
        )?;
        Ok(output)
    }

    fn panicked_tool_call(
        active: &ActiveToolCall,
        payload: Box<dyn Any + Send>,
    ) -> CompletedToolCall {
        record_span_content(
            &active.span,
            "tool.panic",
            &nanocode_tool_host::panic_message(payload),
        );
        let output = ToolOutputBody::Text("aborted".to_owned());
        let duration_ns = elapsed_ns(active.started_at);
        record_tool_span_terminal(&active.span, "failed", "ERROR", duration_ns, &output);
        failed_tool_call(
            active.kind,
            active.call_id.clone(),
            active.name.clone(),
            output,
            None,
            duration_ns,
            Self::completed_tool_work_duration(active),
            None,
        )
    }
}
