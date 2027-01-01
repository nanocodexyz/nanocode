use super::*;
use crate::MessageResponse;
use crate::durability::{ClaudeCourse, Prefix, Restored, RestoredMessage, Standing};
use crate::durability_rt::{EncodedPayload, ResultTiming, StepRecovery};
#[cfg(not(nanocode_gates_only))]
use crate::durability_rt::{Sequence, SequenceLog};
use crate::execution::{BeginRequest, EncodedState, JournalWrite, Settlement};
use crate::sim::{Mutation, mutated};
use nanocode_agent_core::session::TranscriptItem;
use serde_json::value::{RawValue, to_raw_value};
use std::borrow::Cow;
#[cfg(not(nanocode_gates_only))]
use std::collections::BTreeSet;
use std::mem::take;

const HOST_CRASHED: &str = "Tool execution interrupted by a host crash; outcome unknown. Do not assume it did not run or automatically repeat it.";
fn null_raw() -> Result<Box<RawValue>> {
    to_raw_value(&Value::Null).map_err(provider_error)
}
fn inline_state(value: &impl Serialize) -> Result<EncodedState> {
    Ok(EncodedState {
        json: to_raw_value(value).map_err(provider_error)?,
        records: Vec::new(),
    })
}
fn err_result(id: &str, text: impl Into<String>) -> ContentBlock {
    ContentBlock::tool_result_content(id, ToolResultContent::Text(text.into()), true)
}
fn invalid_cp(msg: impl Into<String>) -> NanocodeError {
    NanocodeError::InvalidCheckpoint(msg.into())
}
fn peek_slot<T, R>(slot: &Slot<T>, f: impl FnOnce(&T) -> Option<R>) -> Option<R> {
    let v = slot.take()?;
    let out = f(&v);
    slot.put(v);
    out
}
async fn load_exact(
    policy: &dyn ClaudeExecutionPolicy,
    keys: Vec<EncodedPayload>,
    what: &str,
) -> Result<Vec<EncodedPayload>> {
    let wanted = keys.len();
    let recs = policy.load_records(keys).await?;
    if recs.len() != wanted {
        return Err(recovery_error(format!(
            "loading {wanted} {what} returned {}",
            recs.len()
        )));
    }
    Ok(recs)
}
impl ClaudeBuilder {
    pub(crate) fn folded_execution_policy(
        self,
        policy: Arc<dyn ClaudeExecutionPolicy>,
        restored: Restored,
    ) -> Result<(Self, Vec<u64>, Option<crate::WireStamp>)> {
        let (mut this, synced, stamp) = self.apply_folded_restored(restored)?;
        this.policy = Some(policy);
        Ok((this, synced, stamp))
    }
    pub(super) fn apply_folded_restored(
        mut self,
        mut r: Restored,
    ) -> Result<(Self, Vec<u64>, Option<crate::WireStamp>)> {
        self.folded_route = r.model.clone().map(|m| (m, r.effort));
        self.folded_wire_seed = r.wire_seed;
        self.folded_wire_body = r.wire_body;
        self.folded_system = r.system;
        self.automatic_cache |= r.automatic_cache;
        self.cache_one_hour |= !self.cache_one_hour_explicit && r.cache_one_hour;
        let restore_effort = (!self.thinking_explicit
            && self.effort.is_none()
            && !mutated(Mutation::FoldedEffortDropped))
        .then_some(r.effort)
        .flatten();
        let summary = r
            .summary
            .map(|s| {
                r.messages.remove(0);
                r.words.remove(0);
                r.records.remove(0);
                s
            })
            .unwrap_or_default();
        if mutated(Mutation::SnapshotRecordStale) {
            r.records.rotate_left(1);
        }
        if mutated(Mutation::SnapshotIndexStale) {
            stale_indexes(&mut r.messages);
        }
        let folded = summary.is_empty().then_some(r.messages.len()).unwrap_or(0);
        let settled = r.settled && !mutated(Mutation::SettledRoundUnreplayed);
        let replayed = match (r.round.iter().any(|(_, x)| x.is_none()), settled) {
            (true, _) => r.messages.last(),
            (false, true) => r.messages.get(r.messages.len().wrapping_sub(2)),
            (false, false) => r.answer.as_ref().and_then(|_| r.messages.last()),
        };
        let (stop_reason, stop_details) = r.answer.unwrap_or((StopReason::ToolUse, None));
        let unresolved = replayed.map(|a| {
            let usage = if mutated(Mutation::ResumeForgetsUsage) {
                Usage::default()
            } else {
                r.answer_usage.unwrap_or_else(|| Usage {
                    input_tokens: r.tokens,
                    ..Usage::default()
                })
            };
            Box::new(MessageResponse {
                id: r.previous_message_id.clone().unwrap_or_default(),
                role: Role::Assistant,
                model: r.model.clone().unwrap_or_default(),
                content: a.message().content,
                stop_reason: Some(stop_reason),
                stop_details,
                usage,
                container: r.container.as_ref().map(|id| json!({ "id": id })),
            })
        });
        if !r.round.is_empty() {
            let mut hosted = Vec::new();
            if self.async_tool_yield.is_some()
                && let Some(last) = r.messages.last()
            {
                for b in last.message().content {
                    if let ContentBlock::ToolUse { id, name, .. } = b
                        && super::async_tools::hosted(&name)
                    {
                        hosted.push(id);
                    }
                }
            }
            let results = r
                .round
                .into_iter()
                .map(|(id, res)| match res {
                    Some(ContentBlock::ToolResult {
                        content: ToolResultContent::Text(t),
                        is_error: Some(true),
                        ..
                    }) if t == HOST_CRASHED && hosted.contains(&id) => {
                        super::async_tools::unanswered(id)
                    }
                    Some(res) => res,
                    None if self.async_tool_yield.is_some() => super::async_tools::unanswered(id),
                    None => err_result(&id, HOST_CRASHED),
                })
                .collect();
            r.messages
                .push(RestoredMessage::Typed(Message::tool_results(results)));
        }
        if r.messages.is_empty()
            && summary.is_empty()
            && r.previous_message_id.is_none()
            && r.container.is_none()
        {
            if let Some(effort) = restore_effort {
                self.effort = Some(effort);
                self.thinking_mode = ThinkingMode::of(true, false);
            }
            return self
                .apply_restored(None)
                .map(|this| (this, Vec::new(), None));
        }
        let history = history::History::from(restored_history(r.messages, r.words, r.records)?);
        let synced_stamp =
            (summary.is_empty() && history.len() == folded).then_some(history.wire_stamp());
        let strict_ttl_drop = mutated(Mutation::FoldedDateStrictTtlMatch)
            && (r.cache_one_hour
                || self
                    .folded_system
                    .as_deref()
                    .is_some_and(super::value_has_cache_control));
        let context = (!mutated(Mutation::FoldedDateRefreshed)
            && !strict_ttl_drop
            && (r.prefix.is_some() || r.requested_at > 0))
            .then(|| {
                let (fd, fi) = self
                    .folded_system
                    .as_deref()
                    .map(super::extract_folded_system_context)
                    .unwrap_or((None, None));
                let date = fd
                    .or_else(|| {
                        self.upstream_context
                            .then(|| super::extract_upstream_date(&history))
                            .flatten()
                    })
                    .unwrap_or_else(crate::environment::current_date);
                SystemContext {
                    date,
                    instructions: instructions_key(fi.as_deref()),
                    text: fi.map(Arc::from),
                    requested: r.requested_at,
                    build: crate::environment::build(),
                    prefix: r.prefix,
                    template: None,
                }
            });
        let snapshot = Snapshot {
            model: r.model,
            effort: restore_effort,
            context,
            conversation: Conversation {
                messages: history,
                auto_compaction_suppressed: !summary.is_empty(),
                summary,
                previous_message_id: r.previous_message_id,
                container: r.container,
                unresolved,
                resumed_usage: r.open_usage.map(Box::new),
                ..Conversation::default()
            },
            ..Snapshot::default()
        };
        let synced = snapshot.conversation.messages[..folded]
            .iter()
            .map(HistoryMessage::wire)
            .collect();
        self.apply_restored(Some(snapshot))
            .map(|this| (this, synced, synced_stamp))
    }
    pub(crate) fn folded_standing(mut self, s: Standing) -> Self {
        if mutated(Mutation::StandingUnrestored) {
            return self;
        }
        let Some(snap) = self.restored.as_mut() else {
            return self;
        };
        snap.tasks = s.tasks;
        let c = &mut snap.conversation;
        c.effort_pin = s.effort_pin;
        c.fallback_latch = s.course.fallback_latch;
        c.escalated = s.course.escalated;
        c.summary_refused = s.course.summary_refused && !mutated(Mutation::SummaryRefusalForgotten);
        if let Some(tokens) = s.active_context_tokens {
            c.active_context_tokens = tokens;
        }
        c.auto_compaction_suppressed |= s.suppressed;
        if !mutated(Mutation::CompactionPaceUnrestored) {
            (c.rapid_compactions, c.rounds_since_compaction) =
                (s.rapid_compactions, s.rounds_since_compaction);
        }
        if !mutated(Mutation::TokensAnchorUnrestored) {
            c.tokens_anchor = s.tokens_anchor;
        }
        c.tool_error_streak = s.course.tool_error_streak;
        c.code_calls = s
            .code_rounds
            .into_iter()
            .map(history::CodeRound::from)
            .collect();
        c.code_calls_omitted_rounds = s.code_omitted;
        self
    }
}
fn stale_indexes(messages: &mut [RestoredMessage]) {
    use RestoredMessage as Rm;
    let mut idx: Vec<_> = messages
        .iter()
        .filter_map(|m| match m {
            Rm::Packed { index, .. } => Some(Arc::clone(index)),
            Rm::Cold {
                block, slot, index, ..
            } => index.clone().or_else(|| block.index(*slot).map(Arc::from)),
            Rm::Typed(_) | Rm::Recorded(_) => None,
        })
        .collect();
    idx.rotate_left(1);
    let mut it = idx.into_iter();
    for m in messages {
        match m {
            Rm::Packed { index, .. } => {
                if let Some(s) = it.next() {
                    *index = s;
                }
            }
            Rm::Cold { index, .. } => {
                if let Some(s) = it.next() {
                    *index = Some(s);
                }
            }
            Rm::Typed(_) | Rm::Recorded(_) => {}
        }
    }
}
fn restored_history(
    messages: Vec<RestoredMessage>,
    words: Vec<Option<u32>>,
    records: Vec<Option<Arc<str>>>,
) -> Result<Vec<HistoryMessage>> {
    use RestoredMessage as Rm;
    let bad = |s: &str| NanocodeError::InvalidRequest(s.into());
    let pairs = words
        .into_iter()
        .zip(records)
        .chain(std::iter::repeat((None, None)));
    let mut history: Vec<_> = messages
        .into_iter()
        .zip(pairs)
        .map(|(m, (w, rec))| match m {
            Rm::Typed(m) => Ok(HistoryMessage::folded(m, rec).with_words(w)),
            Rm::Recorded(j) => {
                HistoryMessage::restored(EncodedPayload::from_json(rec.unwrap_or(j)))
                    .map(|m| m.with_words(w))
                    .map_err(|e| bad(&e.to_string()))
            }
            Rm::Packed { json, index } => w
                .and_then(|w| HistoryMessage::unpacked(rec.unwrap_or(json), w, &index))
                .ok_or_else(|| bad("a packed Claude history index does not decode")),
            Rm::Cold { block, slot, index } => {
                let dec = if let Some(idx) = index.as_deref().or_else(|| block.index(slot)) {
                    HistoryMessage::unpacked_cold(
                        history::ColdSlot::new(Arc::clone(&block), slot),
                        w,
                        idx,
                    )
                } else {
                    w.and_then(|w| {
                        let j = block.json_at(slot);
                        let p: Message = serde_json::from_str(&j).ok()?;
                        match crate::agent::packed_index(&j, &p, crate::agent::scan(&j)) {
                            Some(idx) => HistoryMessage::unpacked(j, w, &idx),
                            None => Some(HistoryMessage::folded(p, Some(j)).with_words(Some(w))),
                        }
                    })
                };
                dec.ok_or_else(|| bad("a cold Claude history index does not decode"))
            }
        })
        .collect::<Result<_>>()?;
    history.shrink_to_fit();
    Ok(history)
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Deferred {
    messages: bool,
    strip: bool,
}
impl Deferred {
    #[cfg(not(nanocode_gates_only))]
    pub(super) const fn new(messages: bool) -> Self {
        Self {
            messages,
            strip: false,
        }
    }
    pub(super) const fn holds_messages(self) -> bool {
        self.messages
    }
    pub(super) const fn strip_on_restore(&mut self) {
        self.strip = true;
    }
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Snapshot {
    provider: Cow<'static, str>,
    version: u32,
    pub(super) conversation: Conversation,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) developer_notices: Vec<(String, String)>,
    pub(super) discovered: HashSet<String>,
    pub(super) tasks: Option<Value>,
    #[serde(default)]
    pub(super) model: Option<String>,
    #[serde(default)]
    pub(super) workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) lineage: Option<Lineage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) effort: Option<crate::Effort>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) thinking_disabled: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) fast_mode: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) context: Option<SystemContext>,
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct SystemContext {
    pub(super) date: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) instructions: Option<String>,
    #[serde(default, skip_serializing)]
    pub(super) text: Option<Arc<str>>,
    pub(super) requested: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) build: Option<String>,
    #[serde(default, skip_serializing)]
    pub(super) template: Option<String>,
    #[serde(skip)]
    pub(super) prefix: Option<Arc<Prefix>>,
}
pub(super) fn instructions_key(instructions: Option<&str>) -> Option<String> {
    instructions.map(|t| EncodedPayload::from_json(t.into()).key().to_owned())
}
impl Default for Snapshot {
    fn default() -> Self {
        Self {
            provider: Cow::Borrowed("claude"),
            version: 1,
            conversation: Conversation::default(),
            developer_notices: Vec::new(),
            discovered: HashSet::new(),
            tasks: None,
            model: None,
            workspace: None,
            lineage: None,
            conversation_id: None,
            effort: None,
            thinking_disabled: false,
            context: None,
            fast_mode: false,
        }
    }
}
impl Snapshot {
    pub(super) fn same_persisted(&self, other: &Self) -> bool {
        let (mut a, mut b) = (self.clone(), other.clone());
        for s in [&mut a, &mut b] {
            s.conversation.deferred = None;
            if let Some(c) = &mut s.context {
                (c.text, c.template, c.prefix) = (None, None, None);
            }
        }
        a == b
    }
    #[cfg(not(nanocode_gates_only))]
    pub(super) fn decode_paged(head: Value, pages: ContinuationPages) -> Result<Self> {
        let mut s: Self = serde_json::from_value(head).map_err(provider_error)?;
        apply_pages(&mut s.conversation, pages)?;
        s.validated()
    }
    pub(super) fn decode(value: Value) -> Result<Self> {
        serde_json::from_value::<Self>(value)
            .map_err(provider_error)?
            .validated()
    }
    pub(super) fn validated(self) -> Result<Self> {
        if self.provider != "claude" || self.version != 1 {
            return Err(invalid_cp("unsupported Claude checkpoint version/provider"));
        }
        Ok(self)
    }
    pub(super) fn session_context(&self, workspace: String) -> AgentSessionContext {
        use nanocode_types::responses::{ContentItem as Ci, MessageRole as Mr, ResponseItem as Ri};
        let mut history: Vec<_> = self
            .conversation
            .packed_messages()
            .into_iter()
            .filter(|m| !m.is_effort_update())
            .map(|m| {
                let role = match m.role() {
                    Role::User => Mr::User,
                    Role::Assistant => Mr::Assistant,
                    Role::System => Mr::Developer,
                };
                let parts = m
                    .into_message()
                    .content
                    .into_iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text, .. } => Some(Ci::InputText {
                            text: text.into_boxed_str(),
                        }),
                        _ => None,
                    });
                Ri::message(role, parts)
            })
            .collect();
        for (_, text) in &self.developer_notices {
            history.push(Ri::message(
                Mr::Developer,
                [Ci::InputText {
                    text: text.clone().into_boxed_str(),
                }],
            ));
        }
        AgentSessionContext::from_backend(workspace, history)
    }
    pub(super) fn has_conversation(&self) -> bool {
        !self.conversation.messages.is_empty() || !self.conversation.summary.is_empty()
    }
    fn view(&self) -> Result<ClaudeCheckpointView> {
        let model = self
            .model
            .as_deref()
            .map(|m| {
                (!m.trim().is_empty())
                    .then(|| super::claude_selection(m))
                    .ok_or_else(|| invalid_cp("checkpoint model is not a Claude model"))
            })
            .transpose()?;
        Ok(ClaudeCheckpointView {
            model,
            workspace: self.workspace.clone().filter(|w| !w.is_empty()),
            lineage: self.lineage.clone(),
            transcript: self.transcript(),
        })
    }
    fn transcript(&self) -> Vec<TranscriptItem> {
        use ContentBlock as Cb;
        use TranscriptItem as Ti;
        let tool = |id: &str, name: String, arguments: String| Ti::Tool {
            call_id: id.to_owned(),
            name,
            arguments,
            parent_call_id: None,
        };
        let mut items = Vec::new();
        if !self.conversation.summary.is_empty() {
            items.push(Ti::Assistant(format!(
                "Retained conversation summary:\n{}",
                self.conversation.summary
            )));
        }
        for msg in &self.conversation.messages {
            for b in &msg.view().content {
                match b {
                    Cb::Text { text, .. } => items.push(match msg.role() {
                        Role::Assistant => Ti::Assistant(text.clone()),
                        Role::User => Ti::User(text.clone()),
                        Role::System => continue,
                    }),
                    Cb::Thinking { thinking, .. } if !thinking.trim().is_empty() => {
                        items.push(Ti::Reasoning(thinking.clone()));
                    }
                    Cb::Compaction { content, .. } => {
                        items.push(Ti::Assistant(format!(
                            "Retained conversation summary:\n{content}"
                        )));
                    }
                    Cb::ToolUse {
                        id, name, input, ..
                    }
                    | Cb::ServerToolUse {
                        id, name, input, ..
                    } => {
                        items.push(tool(id, name.clone(), input.to_string()));
                    }
                    Cb::McpToolUse {
                        id,
                        name,
                        server_name,
                        input,
                        ..
                    } => {
                        items.push(tool(
                            id,
                            format!("mcp__{server_name}__{name}"),
                            input.to_string(),
                        ));
                    }
                    _ => {}
                }
            }
        }
        items
    }
}
struct Loaded {
    conversation: Option<Conversation>,
    cursor: Result<Option<Cursor>>,
    selected: HashSet<String>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cursor {
    #[serde(skip)]
    pub(super) recovered_code_index: Option<u32>,
    #[serde(skip)]
    pub(super) unresolved: Option<(u32, MessageResponse)>,
    pub(super) snapshot: Snapshot,
    pub(super) template: MessagesRequest,
    #[serde(default)]
    pub(super) lifecycle_turn_id: String,
    #[serde(default)]
    pub(super) stop_hook_active: bool,
    #[serde(default)]
    pub(super) finish_checked: bool,
    #[serde(default)]
    pub(super) fresh_attempts: u32,
    #[serde(default)]
    pub(super) persistence_nudged: bool,
    #[serde(default)]
    pub(super) instruction_revision: Option<u64>,
    #[serde(default)]
    pub(super) dynamic_tool_names: HashSet<String>,
    #[serde(default)]
    pub(super) wire_profile: Option<crate::FrozenWireProfile>,
    pub(super) threshold: u64,
    pub(super) parallel: bool,
    pub(super) tool_search: bool,
    pub(super) operation: Option<String>,
    pub(super) prepared: bool,
    #[serde(default)]
    pub(super) developer_notice_ids: HashSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) frozen_prompt: Option<Prompt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pending_base: Option<u32>,
    pub(super) pending: history::History,
    pub(super) usage: Usage,
    pub(super) index: u32,
    #[serde(default)]
    pub(super) steers: u32,
    #[serde(default)]
    pub(super) model_step_offset: u32,
    #[serde(default)]
    pub(super) model_receipt_start: Option<u32>,
    #[serde(default)]
    pub(super) context_recovery_attempted: bool,
    #[serde(default)]
    pub(super) output_continuations: u32,
    #[serde(default)]
    pub(super) thinking_only_nudged: bool,
    #[serde(default)]
    pub(super) refusal_recovered: bool,
    #[serde(default)]
    pub(super) refusal_continuations: u32,
}
impl Cursor {
    pub(super) fn host_context(&self, state: &State) -> Option<Arc<str>> {
        state
            .host_context
            .clone()
            .or_else(|| self.operation.as_deref().map(Arc::from))
    }
    pub(super) fn effect<'a>(&'a self, state: &'a State, step: &str) -> Option<Effect<'a>> {
        let model_call = step
            .strip_prefix("model-")
            .and_then(|i| i.parse::<u32>().ok())
            .zip(self.model_receipt_start)
            .is_some_and(|(i, s)| i >= s);
        Some(Effect {
            policy: state.policy.as_deref()?,
            operation: self.operation.as_deref()?,
            step: step.to_owned(),
            held: (!state.journals_continuation()).then_some(&state.held_response),
            model_call,
        })
    }
}
pub(super) struct Effect<'a> {
    policy: &'a dyn ClaudeExecutionPolicy,
    operation: &'a str,
    step: String,
    held: Option<&'a Slot<HeldResponse>>,
    model_call: bool,
}
pub(super) struct HeldResponse {
    operation: String,
    step: String,
    response: MessageResponse,
}
impl Effect<'_> {
    pub(super) fn key(&self) -> (&str, &str) {
        (self.operation, &self.step)
    }
    pub(super) fn scoped(&self, scope: &str) -> Self {
        Self {
            policy: self.policy,
            operation: self.operation,
            step: format!("{scope}-{}", self.step),
            held: self.held,
            model_call: self.model_call,
        }
    }
    pub(super) async fn begin_model(
        &self,
        wire: &crate::PreparedWire,
        writes: Vec<JournalWrite>,
    ) -> Result<Step> {
        let held = self.held.and_then(|slot| {
            peek_slot(slot, |k| {
                (k.operation == self.operation && k.step == self.step).then(|| k.response.clone())
            })
        });
        if let Some(resp) = held {
            if !writes.is_empty() {
                self.policy
                    .commit_writes(self.operation.to_owned(), writes, None)
                    .await?;
            }
            return serde_json::to_value(&resp)
                .map(Step::Replay)
                .map_err(provider_error);
        }
        let req = BeginRequest {
            step_id: self.step.clone(),
            kind: if self.model_call {
                "model_call"
            } else {
                "model"
            }
            .to_owned(),
            input: match self.held {
                Some(_) => null_raw()?,
                None => wire.durable_input().map_err(provider_error)?,
            },
            wire: self.held.is_none().then_some(wire),
            recovery: StepRecovery::Rerun,
        };
        self.admit(writes, req).await
    }
    pub(super) fn hold(&self, response: &MessageResponse) -> bool {
        let Some(held) = self.held else { return false };
        drop(held.put(HeldResponse {
            operation: self.operation.to_owned(),
            step: self.step.clone(),
            response: response.clone(),
        }));
        true
    }
    pub(super) async fn begin_tool(
        &self,
        input: Box<RawValue>,
        writes: Vec<JournalWrite>,
    ) -> Result<Step> {
        let req = BeginRequest {
            step_id: self.step.clone(),
            kind: "tool".to_owned(),
            input,
            wire: None,
            recovery: StepRecovery::AtMostOnce,
        };
        self.admit(writes, req).await
    }
    async fn admit(&self, writes: Vec<JournalWrite>, req: BeginRequest<'_>) -> Result<Step> {
        self.policy
            .commit_writes(self.operation.to_owned(), writes, Some(req))
            .await?
            .ok_or_else(|| recovery_error("the Claude step admission returned no outcome"))
    }
    pub(super) async fn complete(&self, output: Value) -> Result<()> {
        self.policy
            .complete_step(self.operation.to_owned(), self.step.clone(), output)
            .await
    }
    pub(super) async fn refuse(&self, error: &NanocodeError) -> Result<()> {
        self.complete(json!({"refused": error.to_string()})).await
    }
    pub(super) fn completion(&self, output: &impl Serialize) -> Result<JournalWrite> {
        Ok(JournalWrite::Complete {
            step_id: self.step.clone(),
            output: to_raw_value(output).map_err(provider_error)?,
            records: Vec::new(),
        })
    }
    pub(super) fn model_completion(
        &self,
        response: &mut MessageResponse,
        paged: bool,
    ) -> Result<(JournalWrite, Option<EncodedPayload>)> {
        #[derive(Serialize)]
        struct Receipt<'a> {
            content_record: EncodedPayload,
            #[serde(flatten)]
            response: &'a MessageResponse,
        }
        if !paged {
            return Ok((self.completion(response)?, None));
        }
        let mut msg = Message {
            role: Role::Assistant,
            content: take(&mut response.content),
            output_config: None,
        };
        let rec = nanocode_agent_core::events::exact_json(&msg).and_then(|json| {
            let shed = super::history::shed_inputs(&json, &mut msg);
            let rec = EncodedPayload::from_json(Arc::from(json));
            if shed {
                super::history::restore_inputs(&rec, &mut msg)?;
            }
            Ok(rec)
        });
        let out = rec.as_ref().map_err(provider_error).and_then(|r| {
            to_raw_value(&Receipt {
                content_record: r.reference(),
                response,
            })
            .map_err(provider_error)
        });
        response.content = msg.content;
        let rec = rec.map_err(provider_error)?;
        let owner = rec.clone();
        Ok((
            JournalWrite::Complete {
                step_id: self.step.clone(),
                output: out?,
                records: vec![rec],
            },
            Some(owner),
        ))
    }
}
#[derive(Default)]
pub(super) struct Journal {
    operation: Option<String>,
    writes: Vec<JournalWrite>,
}
impl Journal {
    #[cfg(not(nanocode_gates_only))]
    fn advance(&mut self, state: EncodedState) {
        self.writes
            .retain(|w| !matches!(w, JournalWrite::Advance(_)));
        self.writes.push(JournalWrite::Advance(state));
    }
    pub(super) fn complete(&mut self, write: JournalWrite) {
        self.writes.push(write);
    }
    pub(super) fn take(&mut self) -> Vec<JournalWrite> {
        take(&mut self.writes)
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CodeOnlyUpgrade {
    pub(super) code_only_tools: Vec<ClaudeToolSpec>,
    pub(super) notice: String,
}
impl CodeOnlyUpgrade {
    pub(super) fn new(code_only_tools: Vec<ClaudeToolSpec>, tools_disabled: bool) -> Self {
        let notice = if tools_disabled {
            "Harness recovery notice: the interrupted summary request was reissued with the current tool catalog. Produce the requested text-only summary."
        } else {
            "Harness recovery notice: this operation was upgraded to Code Mode. The preceding direct-tool model request was retired with outcome unknown; provider-side effects may already have occurred. Do not automatically repeat them. Reconcile effects before continuing through exec and wait."
        };
        Self {
            code_only_tools,
            notice: notice.into(),
        }
    }
}
pub(super) fn is_code_only_catalog(tools: &[ClaudeToolSpec]) -> bool {
    tools.len() == 2
        && tools.iter().all(is_code_tool)
        && ["exec", "wait"].iter().all(|name| {
            tools.iter().any(|t| match t {
                ClaudeToolSpec::Client(t) => t.name == *name,
                ClaudeToolSpec::Server(t) => t.name == *name,
            })
        })
}
fn is_code_tool(tool: &ClaudeToolSpec) -> bool {
    match tool {
        ClaudeToolSpec::Client(t) => t.name == "exec" || t.name == "wait",
        ClaudeToolSpec::Server(t) => t.kind == nanocode_backend_claude_client::ASYNC_WAIT_TOOL_TYPE,
    }
}
impl State {
    pub(super) async fn load_stored(
        &self,
        messages: &[HistoryMessage],
    ) -> Result<Vec<HistoryMessage>> {
        let unloaded: Vec<_> = messages
            .iter()
            .filter_map(|m| m.unloaded().map(|k| (m, k)))
            .collect();
        if unloaded.is_empty() {
            return Ok(Vec::new());
        }
        let policy = self
            .policy
            .as_deref()
            .ok_or_else(|| provider_error("stored Claude messages load through their policy"))?;
        let keys = unloaded
            .iter()
            .map(|(_, k)| EncodedPayload::from_key(k))
            .collect();
        let recs = load_exact(policy, keys, "stored messages").await?;
        for ((m, _), r) in unloaded.iter().zip(&recs) {
            m.load(Some(r.shared_json().map_err(provider_error)?));
        }
        Ok(unloaded.into_iter().map(|(m, _)| m.clone()).collect())
    }
    #[inline(never)]
    pub(super) fn load_all<'a>(
        &'a self,
        lists: &'a [&'a [HistoryMessage]],
    ) -> AgentFuture<'a, Result<()>> {
        Box::pin(async move {
            for messages in lists {
                if messages.iter().any(HistoryMessage::is_unloaded) {
                    drop(self.load_stored(messages).await?);
                }
            }
            Ok(())
        })
    }
    pub(super) fn unload_stored(loaded: Vec<HistoryMessage>) {
        loaded.iter().for_each(|m| m.load(None));
    }
    pub(super) async fn lend_conversation(&self) -> Result<owner::Lent<Conversation>> {
        let mut conv = self.conversation.lend().await?;
        self.restore_deferred(&mut conv).await?;
        Ok(conv)
    }
    #[cfg(nanocode_gates_only)]
    pub(super) async fn restore_deferred(&self, _conversation: &mut Conversation) -> Result<()> {
        Ok(())
    }
    #[cfg(not(nanocode_gates_only))]
    pub(super) async fn restore_deferred(&self, conv: &mut Conversation) -> Result<()> {
        let Some(deferred) = conv.deferred else {
            return Ok(());
        };
        let (restored, stopped) = self.restored_conversation(deferred).await?;
        assert!(
            restored.deferred.is_none(),
            "a restored conversation holds its messages"
        );
        self.developer_notices
            .update(|q| q.extend(stopped.iter().cloned()));
        *conv = restored;
        Ok(())
    }
    #[cfg(not(nanocode_gates_only))]
    pub(super) async fn restored_conversation(
        &self,
        deferred: Deferred,
    ) -> Result<(Conversation, Vec<(String, String)>)> {
        let policy = self.policy.as_deref().ok_or_else(|| {
            invalid_cp("a deferred Claude conversation restores only under its policy")
        })?;
        let cont = policy.restored_conversation().await?.ok_or_else(|| {
            invalid_cp("the policy holds no stored Claude conversation to restore")
        })?;
        let mut pages = cont
            .pages
            .ok_or_else(|| invalid_cp("a stored Claude conversation has no pages"))?;
        let admits = pages.admits.take();
        let referenced = admits.is_some() || pages.messages.iter().any(|m| m.json().is_err());
        let payloads = if referenced {
            take(&mut pages.messages)
        } else {
            Vec::new()
        };
        let mut restored = Snapshot::decode_paged(cont.head, pages)?.conversation;
        let texts = if referenced {
            let (msgs, tool_uses, texts) = self.indexed_messages(policy, payloads).await?;
            restored.messages = msgs.into();
            if let Some(unadmitted) = admits {
                restored
                    .admitted_tool_ids
                    .extend(tool_uses.into_iter().filter(|id| !unadmitted.contains(id)));
            }
            Some(texts)
        } else {
            None
        };
        if deferred.strip {
            strip_tool_changes(&mut restored.messages);
        }
        let queued = self.developer_notices.get();
        let stopped = match texts {
            Some(t) => stopped_in_texts(&self.session_id, &t, &queued),
            None => stopped_background_notices(&self.session_id, &restored.messages, &queued),
        };
        Ok((restored, stopped))
    }
    #[cfg(not(nanocode_gates_only))]
    async fn indexed_messages(
        &self,
        policy: &dyn ClaudeExecutionPolicy,
        payloads: Vec<EncodedPayload>,
    ) -> Result<(Vec<HistoryMessage>, Vec<String>, Vec<String>)> {
        let budget = self.memory_budget.as_ref().ok_or_else(|| {
            recovery_error("stored Claude messages restore as an index only under a bounded budget")
        })?;
        let max = budget
            .bytes_max()
            .expect("a restore indexes under a bounded budget");
        let wanted = payloads.len();
        let (mut msgs, mut tool_uses, mut texts) =
            (Vec::with_capacity(wanted), Vec::new(), Vec::new());
        let share = max / BODY_READS_IN_BUDGET / RECORD_READ_BYTES_PER_VALUE_BYTE;
        let (mut count, mut largest, mut resident) = (1usize, 0u64, 0u64);
        let mut it = payloads.into_iter().peekable();
        while let Some(payload) = it.next() {
            if payload.json().is_ok() {
                let m = decode_stored(vec![payload])?
                    .pop()
                    .expect("a decoded record is one message");
                texts.extend(background_texts(&self.session_id, std::slice::from_ref(&m)));
                tool_uses.extend(history::tool_use_ids(&m));
                msgs.push(m);
                continue;
            }
            let mut keys = vec![payload];
            while keys.len() < count && it.peek().is_some_and(|n| n.json().is_err()) {
                keys.extend(it.next());
            }
            let recs = load_exact(policy, keys, "stored Claude messages").await?;
            let bytes = recs
                .iter()
                .map(|r| r.json().map(|j| j.len() as u64))
                .sum::<std::result::Result<u64, _>>()
                .map_err(provider_error)?;
            assert!(!recs.is_empty(), "a restore batch reads a record");
            assert!(
                recs.len() <= count,
                "a restore batch reads at most its count"
            );
            let max_rec = recs
                .iter()
                .filter_map(|r| r.json().ok())
                .map(|j| j.len() as u64)
                .max()
                .unwrap_or(0);
            largest = largest.max(max_rec).max(1);
            count = (count * RESTORE_BATCH_GROWTH)
                .min(usize::try_from(share / largest).unwrap_or(usize::MAX))
                .max(1);
            crate::sim::loaded(0, bytes);
            let hold = budget
                .reserve(read_cost(bytes, max))
                .await
                .map_err(provider_error)?;
            for rec in recs {
                let len = rec.json().map_err(provider_error)?.len() as u64;
                let m = HistoryMessage::restored(rec).map_err(provider_error)?;
                texts.extend(background_texts(&self.session_id, std::slice::from_ref(&m)));
                tool_uses.extend(history::tool_use_ids(&m));
                if resident + len <= share {
                    resident += len;
                } else {
                    m.index_only();
                }
                m.committed();
                msgs.push(m);
            }
            assert!(
                resident <= share,
                "restored owners stay within one read share"
            );
            drop(hold);
        }
        assert_eq!(
            msgs.len(),
            wanted,
            "a restore keeps one entry per stored message"
        );
        Ok((msgs, tool_uses, texts))
    }
    pub(super) fn code_only_tools(&self) -> Vec<ClaudeToolSpec> {
        self.available_tools()
            .into_iter()
            .filter(is_code_tool)
            .collect()
    }
    pub(super) fn classify_code_only_tools(&self, cursor: &mut Cursor) {
        cursor.dynamic_tool_names = self
            .dynamic_catalog()
            .into_iter()
            .filter_map(|(d, _)| {
                cursor
                    .template
                    .tools
                    .iter()
                    .any(|t| matches!(t, ClaudeToolSpec::Client(a) if a == &d))
                    .then_some(d.name)
            })
            .collect();
    }
    fn rebind_code_only_tools(&self, cursor: &mut Cursor, messages: &mut history::History) {
        if !self.code_only
            || !cursor.dynamic_tool_names.is_empty()
            || !is_code_only_catalog(&cursor.template.tools)
            || mutated(Mutation::CodeOnlyToolsStayStatic)
        {
            return;
        }
        let in_place = mutated(Mutation::CodeOnlyRebindMutatesTemplate)
            || crate::openai_responses::is_openai_model(&cursor.template.model);
        let mut additions = Vec::new();
        for (def, _) in self.dynamic_catalog() {
            let Some(admitted) = cursor.template.tools.iter_mut().find_map(|t| match t {
                ClaudeToolSpec::Client(t) if t.name == def.name => Some(t),
                _ => None,
            }) else {
                continue;
            };
            cursor.dynamic_tool_names.insert(def.name.clone());
            if in_place {
                *admitted = def;
            } else if *admitted != def {
                additions.push(def);
            }
        }
        if !additions.is_empty() {
            let offered = super::effective_offered_tools(&cursor.template.tools, messages);
            let content: Vec<_> = additions
                .into_iter()
                .filter_map(|def| {
                    let val = super::offered_tool_value(&def);
                    (offered.get(&def.name) != Some(&val)).then(|| ContentBlock::ToolAddition {
                        tool: json!({ "type": "tool_definition", "definition": val }),
                        extra: std::collections::BTreeMap::new(),
                    })
                })
                .collect();
            if !content.is_empty() {
                messages.push(
                    Message {
                        role: Role::System,
                        content,
                        output_config: None,
                    }
                    .into(),
                );
            }
        }
    }
    #[cfg_attr(target_family = "wasm", allow(clippy::missing_const_for_fn))]
    fn task_snapshot(&self) -> Result<Option<Value>> {
        #[cfg(not(target_family = "wasm"))]
        {
            self.task_board
                .as_ref()
                .map(|t| t.snapshot().map_err(provider_error))
                .transpose()
        }
        #[cfg(target_family = "wasm")]
        {
            Ok(None)
        }
    }
    fn restore_tasks(&self, tasks: Option<Value>) -> Result<()> {
        let Some(tasks) = tasks else { return Ok(()) };
        #[cfg(not(target_family = "wasm"))]
        {
            self.task_board
                .as_ref()
                .ok_or_else(|| unsupported("Claude task checkpoint requires a task board"))?
                .restore(tasks)
                .map_err(provider_error)
        }
        #[cfg(target_family = "wasm")]
        {
            let _ = tasks;
            Err(unsupported(
                "Claude task checkpoint restoration requires a native target with tools and a task board",
            ))
        }
    }
    pub(super) fn snapshot(&self, conv: &Conversation) -> std::future::Ready<Result<Snapshot>> {
        std::future::ready(self.snapshot_sync(conv))
    }
    #[inline(never)]
    fn snapshot_sync(&self, conv: &Conversation) -> Result<Snapshot> {
        Ok(Snapshot {
            conversation: conv.clone(),
            developer_notices: Vec::clone(&self.developer_notices.get()),
            discovered: HashSet::clone(&self.discovered.get()),
            tasks: self.task_snapshot()?,
            model: Some(self.model()),
            workspace: Some(self.workspace()),
            lineage: Some(self.lineage.clone()),
            conversation_id: Some(self.conversation_id.clone()),
            effort: self.effort(),
            thinking_disabled: self.thinking_mode.get().disabled(),
            fast_mode: self.fast_mode.load(Ordering::SeqCst),
            context: self.kept_context().filter(|_| !self.holds_back_formats()),
            ..Snapshot::default()
        })
    }
    async fn merge_developer_notices(
        &self,
        policy: &dyn ClaudeExecutionPolicy,
        op: &str,
        selected: &mut HashSet<String>,
    ) -> Result<()> {
        let notices = policy.developer_notices(op.to_owned()).await?;
        for (id, _) in &notices {
            selected.remove(id);
        }
        self.developer_notices.update(|q| {
            for n in &notices {
                if !q.iter().any(|(id, _)| id == &n.0) {
                    q.push(n.clone());
                }
            }
        });
        Ok(())
    }
    async fn load(&self, op: String, mut selected: HashSet<String>) -> Loaded {
        let policy = self
            .policy
            .as_deref()
            .expect("a Claude continuation loads only under a policy");
        let mut conv = None;
        let held = peek_slot(&self.held, |h| {
            (h.operation.as_deref() == Some(&op)).then(|| h.clone())
        });
        let cont = match held {
            Some(h) => Ok(Some(Err(h))),
            None => policy
                .continuation_paged(op.clone())
                .await
                .map(|c| c.map(Ok)),
        };
        let cursor = match cont {
            Ok(Some(Ok(c))) => {
                let mut cur = match serde_json::from_value::<Cursor>(c.head).map_err(recovery_error)
                {
                    Ok(c) => c,
                    Err(e) => {
                        return Loaded {
                            conversation: conv,
                            cursor: Err(e),
                            selected,
                        };
                    }
                };
                #[cfg(not(nanocode_gates_only))]
                if let Some(p) = c.pages
                    && let Err(e) = apply_pages(&mut cur.snapshot.conversation, p)
                {
                    return Loaded {
                        conversation: conv,
                        cursor: Err(e),
                        selected,
                    };
                }
                if let Some(base) = cur.pending_base.take() {
                    let Some(prefix) = usize::try_from(base)
                        .ok()
                        .and_then(|b| cur.snapshot.conversation.messages.get(..b))
                    else {
                        let e = recovery_error(
                            "Claude continuation pending prefix exceeds its conversation",
                        );
                        return Loaded {
                            conversation: conv,
                            cursor: Err(e),
                            selected,
                        };
                    };
                    cur.pending = prefix
                        .iter()
                        .cloned()
                        .chain(take(&mut cur.pending))
                        .collect();
                }
                self.resume_cursor(policy, &op, cur, &mut conv)
                    .await
                    .map(Some)
            }
            Ok(Some(Err(h))) => self
                .resume_cursor(policy, &op, h, &mut conv)
                .await
                .map(Some),
            Ok(None) => self
                .merge_developer_notices(policy, &op, &mut selected)
                .await
                .map(|()| None),
            Err(e) => Err(e),
        };
        Loaded {
            conversation: conv,
            cursor,
            selected,
        }
    }
    async fn resume_cursor(
        &self,
        policy: &dyn ClaudeExecutionPolicy,
        op: &str,
        mut cursor: Cursor,
        restored: &mut Option<Conversation>,
    ) -> Result<Cursor> {
        cursor.recovered_code_index = Some(cursor.index);
        cursor
            .model_receipt_start
            .get_or_insert(cursor.index.saturating_add(1));
        if cursor.operation.as_deref() != Some(op)
            || cursor.snapshot.provider != "claude"
            || cursor.snapshot.version != 1
        {
            return Err(recovery_error("invalid Claude execution continuation"));
        }
        let snap = take(&mut cursor.snapshot);
        self.restore_tasks(snap.tasks).map_err(recovery_error)?;
        self.discovered.set(snap.discovered);
        self.developer_notices.set(snap.developer_notices);
        let mut conv = snap.conversation;
        self.merge_developer_notices(policy, op, &mut cursor.developer_notice_ids)
            .await?;
        self.rebind_code_only_tools(&mut cursor, &mut conv.messages);
        *restored = Some(conv);
        Ok(cursor)
    }
    pub(super) async fn cursor(
        &self,
        conv: &mut Conversation,
        operation: Option<&str>,
        speed: Option<crate::Speed>,
        prompt: Option<&Prompt>,
        mut developer_notice_ids: HashSet<String>,
        journal: &mut Journal,
    ) -> Result<Cursor> {
        if let (Some(_), Some(op)) = (&self.policy, operation) {
            let (state, op) = (self.shared(), op.to_owned());
            let loaded = self
                .session()
                .persist(move || {
                    Box::pin(async move { state.load(op, developer_notice_ids).await })
                })
                .await?;
            developer_notice_ids = loaded.selected;
            if let Some(restored) = loaded.conversation {
                *conv = restored;
            }
            if let Some(cur) = loaded.cursor? {
                journal.operation.clone_from(&cur.operation);
                return Ok(cur);
            }
        }
        self.outlived_cache(operation);
        let mut template = self.request_template(speed, conv.effort_pin);
        if self.lineage.depth > 0 {
            conv.fallback_latch = FallbackLatch::Main;
        }
        if conv.escalated
            && let Some(esc) = &self.escalation
        {
            self.retarget_template_model(&mut template, &esc.model);
        }
        if let Some(model) = conv.fallback_latch.model() {
            self.retarget_template_model(&mut template, model);
        }
        let kept = self.kept_prefix.get();
        let dyn_set: HashSet<_> = if self.dynamic_tools.is_empty() {
            HashSet::new()
        } else {
            self.dynamic_catalog()
                .into_iter()
                .map(|(d, _)| d.name)
                .collect()
        };
        let keep_static = mutated(Mutation::KeptToolsStayStatic);
        let mut static_names: HashSet<&str> = self.tools.iter().map(|t| t.name.as_str()).collect();
        for t in kept.iter().flat_map(|k| &k.tools) {
            if let ClaudeToolSpec::Client(t) = t
                && (!dyn_set.contains(&t.name) || keep_static)
            {
                static_names.insert(&t.name);
            }
        }
        let dynamic_tool_names = template
            .tools
            .iter()
            .filter_map(|t| match t {
                ClaudeToolSpec::Client(t) if !static_names.contains(t.name.as_str()) => {
                    Some(t.name.clone())
                }
                _ => None,
            })
            .collect();
        let wire_profile = self
            .client
            .freeze_wire_profile(template.cache_control.is_some());
        let frozen_prompt = prompt
            .filter(|p| {
                matches!(
                    p.instruction,
                    nanocode_agent_core::input::PromptInput::Content(_)
                )
            })
            .cloned();
        let mut cursor = Cursor {
            recovered_code_index: None,
            unresolved: None,
            lifecycle_turn_id: candidate_id("lifecycle"),
            stop_hook_active: false,
            finish_checked: false,
            fresh_attempts: 0,
            persistence_nudged: false,
            instruction_revision: None,
            snapshot: Snapshot::default(),
            template,
            dynamic_tool_names,
            wire_profile: Some(wire_profile),
            threshold: self.compaction_threshold(),
            parallel: self.parallel_tools,
            tool_search: self.client_tool_search,
            operation: operation.map(str::to_owned),
            prepared: false,
            developer_notice_ids,
            frozen_prompt,
            pending_base: None,
            pending: history::History::default(),
            usage: Usage::default(),
            index: 0,
            steers: 0,
            model_step_offset: 1,
            model_receipt_start: Some(0),
            context_recovery_attempted: false,
            output_continuations: 0,
            thinking_only_nudged: false,
            refusal_recovered: false,
            refusal_continuations: 0,
        };
        #[cfg(not(target_family = "wasm"))]
        if self.policy.is_some() && self.task_board.is_some() {
            cursor.parallel = false;
        }
        let resumed_usage = conv
            .resumed_usage
            .take()
            .filter(|r| operation == Some(r.0.as_str()));
        if let (Some(policy), Some(op)) = (&self.policy, operation)
            && let Some(calls) = policy.resumed(op)
            && !mutated(Mutation::FoldResumeReadmits)
        {
            cursor.prepared = true;
            if !mutated(Mutation::ResumeDropsRevision) {
                cursor.instruction_revision = prompt.and_then(Prompt::instruction_revision);
            }
            cursor.index = calls;
            let mut usage = resumed_usage.as_deref().map(|(_, total, _)| total.clone());
            if let Some(round) = conv.unresolved.take()
                && let Some(idx) = calls.checked_sub(1)
                && !mutated(Mutation::UnresolvedReadReportedUnknown)
            {
                let answered = conv
                    .messages
                    .last()
                    .is_some_and(|l| l.role() == Role::Assistant);
                let results = if answered { None } else { conv.messages.pop() };
                let assistant = conv.messages.pop();
                assert!(
                    (answered || results.is_some()) && assistant.is_some(),
                    "an unresolved round or a final answer ends the restored conversation"
                );
                (cursor.index, cursor.unresolved) = (idx, Some((idx, *round)));
                usage = resumed_usage.as_deref().map(|(_, _, prior)| prior.clone());
            }
            if let Some(u) = usage
                && !mutated(Mutation::ResumeDropsUsage)
            {
                cursor.usage = u;
            }
            cursor.pending = conv.packed_messages();
            journal.operation.clone_from(&cursor.operation);
        } else if let Some((_, total, _)) = resumed_usage.as_deref()
            && !mutated(Mutation::ResumeDropsUsage)
        {
            cursor.usage = total.clone();
        }
        Ok(cursor)
    }
    pub(super) async fn stage_cursor(
        &self,
        cursor: &mut Cursor,
        conv: &mut Conversation,
        journal: &mut Journal,
    ) -> Result<()> {
        if journal.operation.is_none() {
            self.defer_cursor(cursor, conv, journal).await?;
        }
        Ok(())
    }
    pub(super) async fn compaction_started(&self, cursor: &Cursor, index: u32) -> Result<bool> {
        let (Some(p), Some(op)) = (&self.policy, &cursor.operation) else {
            return Ok(false);
        };
        p.compaction_started(op.clone(), format!("compact-{index}"))
            .await
    }
    pub(super) fn persists(&self, cursor: &Cursor) -> bool {
        self.policy.is_some() && cursor.operation.is_some()
    }
    pub(super) fn holds_back_formats(&self) -> bool {
        self.policy.as_ref().is_some_and(|p| p.holds_back_formats())
    }
    pub(super) fn pages_messages(&self) -> bool {
        !cfg!(nanocode_gates_only) && self.policy.as_ref().is_some_and(|p| p.pages_messages())
    }
    fn journals_continuation(&self) -> bool {
        if cfg!(nanocode_gates_only) {
            self.policy.is_none()
        } else {
            self.policy
                .as_ref()
                .is_none_or(|p| p.journals_continuation())
        }
    }
    pub(super) fn retain_pending(&self, cursor: &mut Cursor, pending: &history::History) {
        if self.persists(cursor) {
            if cursor.pending.is_empty()
                && let Some(spare) = self.cursor_lists.take()
            {
                cursor.pending = spare;
            }
            cursor.pending.refill(pending);
        }
    }
    fn defer_cursor_held(
        &self,
        cursor: &mut Cursor,
        conv: &mut Conversation,
        journal: &mut Journal,
    ) -> Result<bool> {
        if self.code_only && !is_code_only_catalog(&cursor.template.tools) {
            cursor.template.tools = self.code_only_tools();
            self.classify_code_only_tools(cursor);
            cursor.tool_search = false;
        }
        if !self.persists(cursor) {
            return Ok(true);
        }
        if self.journals_continuation() {
            return Ok(false);
        }
        let committed = take(&mut conv.messages);
        let snap = self.snapshot_sync(conv);
        conv.messages = committed;
        let mut snap = snap?;
        snap.context = None;
        if !mutated(Mutation::RetryReadmits) {
            let (mut msgs, mut pend) = self.held.take().map_or_else(
                || self.held_lists.take().unwrap_or_default(),
                |h| (h.snapshot.conversation.messages, h.pending),
            );
            msgs.refill(&conv.messages);
            snap.conversation.messages = msgs;
            let (ks, kp) = (take(&mut cursor.snapshot), take(&mut cursor.pending));
            let mut held = cursor.clone();
            (cursor.snapshot, cursor.pending) = (ks, kp);
            pend.refill(&cursor.pending);
            (held.pending, held.snapshot) = (pend, snap);
            assert_eq!(
                held.pending.len(),
                cursor.pending.len(),
                "a held cursor holds the pending history"
            );
            let round = held.index;
            drop(self.held.put(held));
            if let (Some(p), Some(op)) = (self.policy.as_deref(), cursor.operation.as_deref()) {
                p.passed(op, round);
            }
        }
        journal.operation.clone_from(&cursor.operation);
        self.persistence_ready.notify_waiters();
        Ok(true)
    }
    #[cfg(nanocode_gates_only)]
    #[inline(never)]
    pub(super) fn defer_cursor(
        &self,
        cursor: &mut Cursor,
        conv: &mut Conversation,
        journal: &mut Journal,
    ) -> std::future::Ready<Result<()>> {
        std::future::ready(self.defer_cursor_held(cursor, conv, journal).map(|_| ()))
    }
    #[cfg(not(nanocode_gates_only))]
    #[inline(never)]
    pub(super) fn defer_cursor<'a>(
        &'a self,
        cursor: &'a mut Cursor,
        conv: &'a mut Conversation,
        journal: &'a mut Journal,
    ) -> AgentFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.defer_cursor_held(cursor, conv, journal)? {
                return Ok(());
            }
            cursor.snapshot = self.snapshot(&Conversation::default()).await?;
            cursor.snapshot.context = None;
            cursor.snapshot.conversation = take(conv);
            let mut paging = self.paging.take().unwrap_or_default();
            paging.stored(self.policy.as_deref());
            let pooled = async {
                if let Some(pol) = self.policy.as_ref().filter(|p| p.pages_messages()) {
                    let prompt = TemplatePrompt {
                        system: cursor.template.system.as_ref(),
                        tools: &cursor.template.tools,
                    };
                    let rec = template_record(&prompt, &mut paging)?;
                    if paging.pooled.as_deref() != Some(rec.key()) && pol.pool(rec.clone()).await? {
                        paging.pooled = Some(rec.key().to_owned());
                    }
                }
                Ok::<(), NanocodeError>(())
            }
            .await;
            let enc =
                pooled.and_then(|()| encode_cursor(cursor, self.pages_messages(), &mut paging));
            self.paging.put(paging);
            *conv = take(&mut cursor.snapshot).conversation;
            journal.operation.clone_from(&cursor.operation);
            journal.advance(enc?);
            Ok(())
        })
    }
    #[inline(never)]
    pub(super) fn flush_for_lifecycle<'a>(
        &'a self,
        event: &'a crate::ClaudeLifecycleEvent,
        cursor: &'a mut Cursor,
        conv: &'a mut Conversation,
        journal: &'a mut Journal,
    ) -> AgentFuture<'a, Result<()>> {
        Box::pin(async move {
            if self.tool_hooks.iter().any(|h| h.handles_lifecycle(event)) {
                self.stage_cursor(cursor, conv, journal).await?;
                self.flush_journal(journal).await?;
            }
            Ok(())
        })
    }
    async fn write_journal(&self, journal: &mut Journal, commit: bool) -> Result<()> {
        let (Some(p), Some(op)) = (&self.policy, journal.operation.clone()) else {
            return Ok(());
        };
        let writes = journal.take();
        if writes.is_empty() {
            return Ok(());
        }
        let advanced = writes.iter().any(|w| matches!(w, JournalWrite::Advance(_)));
        if commit {
            p.commit_writes(op, writes, None).await?;
            if advanced {
                self.committed();
            }
        } else {
            p.defer_writes(op, writes).await?;
        }
        if advanced {
            self.persistence_ready.notify_waiters();
        }
        Ok(())
    }
    pub(super) async fn defer_journal(&self, journal: &mut Journal) -> Result<()> {
        self.write_journal(journal, false).await
    }
    #[inline(never)]
    pub(super) fn flush_journal<'a>(
        &'a self,
        journal: &'a mut Journal,
    ) -> AgentFuture<'a, Result<()>> {
        Box::pin(self.write_journal(journal, true))
    }
    fn committed(&self) {
        #[cfg(not(nanocode_gates_only))]
        if let Some(mut paging) = self.paging.take() {
            paging.committed(self.memory_budget.is_some());
            self.paging.put(paging);
        }
    }
    async fn finish_op(&self, key: BackendTurnKey, res: Result<()>) -> Result<()> {
        let cleared = self
            .steering()
            .call(move |turns| {
                if let Some(t) = turns.get_mut(&key) {
                    t.operation = None;
                }
            })
            .await;
        self.persistence_ready.notify_waiters();
        res.and(cleared)
    }
    pub(super) async fn settle(
        &self,
        conv: &mut Conversation,
        request: &BackendPrompt,
        result: &Result<TurnResult>,
    ) -> Result<()> {
        let (Some(policy), Some(op)) = (&self.policy, &request.request_id) else {
            return Ok(());
        };
        if result
            .as_ref()
            .err()
            .is_some_and(|e| e.execution_policy_disposition().is_some())
        {
            self.life.stop();
            return Ok(());
        }
        let state = self.shared();
        let (policy, op, key) = (Arc::clone(policy), op.clone(), request.key);
        if matches!(result, Err(NanocodeError::TurnCancelled)) && self.life.closing() {
            return self
                .session()
                .persist(move || {
                    Box::pin(async move { state.finish_op(key, policy.release(op).await).await })
                })
                .await?;
        }
        loop {
            let seen = self
                .session
                .get()
                .map_or(0, crate::session::Session::revision);
            let (checkpoint, settlement) = self.settlement(conv, &policy, result).await?;
            let (state, policy, op) = (Arc::clone(&state), Arc::clone(&policy), op.clone());
            let settled = self
                .session()
                .persist_at(seen, move || {
                    Box::pin(async move {
                        let settled = policy.settle_encoded(op, checkpoint, settlement).await;
                        if settled.is_err() {
                            state.life.stop();
                        } else {
                            state.committed();
                        }
                        state.finish_op(key, settled).await
                    })
                })
                .await?;
            if let Some(settled) = settled {
                return settled;
            }
        }
    }
    async fn settlement(
        &self,
        conv: &mut Conversation,
        policy: &Arc<dyn ClaudeExecutionPolicy>,
        result: &Result<TurnResult>,
    ) -> Result<(EncodedState, Settlement)> {
        if !policy.journals_continuation() {
            let settlement = settlement_of(result, None)?;
            if !matches!(settlement, Settlement::FailAttempt(_)) {
                if let Some(h) = self.held.take() {
                    self.held_lists
                        .put((h.snapshot.conversation.messages, h.pending));
                }
                drop(self.held_response.take());
            }
            return Ok((inline_state(&Value::Null)?, settlement));
        }
        #[cfg(not(nanocode_gates_only))]
        {
            let mut snap = self.snapshot(&Conversation::default()).await?;
            snap.conversation = take(conv);
            let mut paging = self.paging.take().unwrap_or_default();
            paging.stored(Some(&**policy));
            let cp = encode_snapshot(&mut snap, policy.pages_messages(), &mut paging);
            self.paging.put(paging);
            *conv = snap.conversation;
            let last = conv.messages.last().filter(|_| policy.pages_messages());
            Ok((cp?, settlement_of(result, last)?))
        }
        #[cfg(nanocode_gates_only)]
        {
            let _ = conv;
            Ok((inline_state(&Value::Null)?, settlement_of(result, None)?))
        }
    }
    #[inline(never)]
    pub(super) fn durable_tool<'a>(
        &'a self,
        control: (&'a Cursor, &'a Cancellation),
        call: (&'a str, &'a str, super::history::ToolInput, bool),
        handler: Option<&'a Handler>,
        events: &'a AgentEventPublisher,
        journal: (Vec<JournalWrite>, ResultTiming),
    ) -> AgentFuture<'a, Result<(ContentBlock, Option<JournalWrite>)>> {
        Box::pin(self.durable_tool_inner(control, call, handler, events, journal))
    }
    async fn durable_tool_inner(
        &self,
        (cursor, cancel): (&Cursor, &Cancellation),
        (
            id,
            name,
            super::history::ToolInput {
                value: input,
                recorded: shared,
            },
            cell,
        ): (&str, &str, super::history::ToolInput, bool),
        handler: Option<&Handler>,
        events: &AgentEventPublisher,
        (writes, timing): (Vec<JournalWrite>, ResultTiming),
    ) -> Result<(ContentBlock, Option<JournalWrite>)> {
        #[derive(Serialize)]
        struct Call<'a> {
            id: &'a str,
            input: &'a RawInput,
            name: &'a str,
        }
        #[derive(Serialize)]
        struct Completed<'a> {
            result: &'a ContentBlock,
            tasks: Option<Value>,
            discovered: &'a HashSet<String>,
        }
        let index = cursor.index;
        let effect = cursor.effect(self, &format!("tool-{index}-{id}"));
        let admitted = if let Some(eff) = &effect {
            let payload = if self.pages_messages() {
                to_raw_value(&Call {
                    id,
                    input: &input,
                    name,
                })
                .map_err(provider_error)?
            } else {
                null_raw()?
            };
            eff.begin_tool(payload, writes).await?
        } else {
            Step::Execute
        };
        let interrupted = match &admitted {
            Step::Interrupted => true,
            Step::Replay(_) => false,
            Step::Execute => self.unanswered_intent(id, name).await?,
        };
        if let Step::Replay(value) = admitted {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Receipt {
                result: ContentBlock,
                tasks: Option<Value>,
                discovered: HashSet<String>,
            }
            let mut receipt: Receipt = serde_json::from_value(value).map_err(recovery_error)?;
            let content = match &mut receipt.result {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } if tool_use_id == id => content,
                _ => {
                    return Err(recovery_error(
                        "tool receipt does not match the admitted call",
                    ));
                }
            };
            super::images::prepare_tool_images_tracking(
                content,
                crate::prompt::ImageResolution::of(&cursor.template.model),
                &self.images,
                Some(&self.blob_sizes),
            )
            .await?;
            self.restore_tasks(receipt.tasks).map_err(recovery_error)?;
            self.discovered
                .update(|d| d.extend(receipt.discovered.iter().cloned()));
            return Ok((receipt.result, None));
        }
        let unknown = || {
            err_result(
                id,
                "Tool execution interrupted; outcome unknown. Do not assume it did not run or automatically repeat it.",
            )
        };
        let recovered = match handler {
            Some(_) if interrupted => {
                self.recover_tool(id, name, events, (cursor, cancel))
                    .await?
            }
            _ => Recovered::Unknown,
        };
        let was_interrupted = interrupted;
        let undispatched = matches!(recovered, Recovered::NotDispatched);
        let recovered = match (recovered, handler) {
            (Recovered::Reply(r), Some(h)) => Some((r, h)),
            _ => None,
        };
        let interrupted = interrupted && recovered.is_none() && !undispatched;
        let input_value = input.to_value();
        drop(input);
        let checked = handler
            .filter(|_| crate::upstream::tool_definition(name).is_some())
            .and_then(|_| {
                cursor.template.tools.iter().find_map(|t| match t {
                    ClaudeToolSpec::Client(t) if t.name == name => {
                        Some(crate::tools::input::validate(
                            name,
                            t.input_schema.as_value(),
                            &input_value,
                        ))
                    }
                    _ => None,
                })
            });
        let unparsed = input_value
            .as_object()
            .filter(|m| m.len() == 1)
            .and_then(|m| m.get("__unparsedToolInput"))
            .and_then(|u| Some((u.get("raw")?.as_str()?.to_owned(), u.get("len")?.as_u64()?)));
        let (called, invalid) = match checked {
            _ if recovered.is_some() => ((input_value, shared), None),
            Some(Ok(Some(coerced))) => ((coerced, None), None),
            Some(Err(e)) => ((input_value, shared), Some(e)),
            Some(Ok(None)) | None => ((input_value, shared), None),
        };
        let mut emit_unknown = interrupted;
        let mut result = if let Some((reply, h)) = recovered {
            self.call_tool(
                id,
                name,
                called,
                h,
                events,
                (cursor, cancel, Some(reply), cell),
            )
            .await?
        } else if let Some(settled) = self.settled_fact(id).await? {
            emit_unknown |= was_interrupted;
            settled
        } else if interrupted {
            let content = ToolResultContent::Text(HOST_CRASHED.into());
            if self.facts().is_some_and(|f| f.facts_only()) {
                self.fact_result(id, &content, true, None, None, None, None)
                    .await?;
            }
            ContentBlock::tool_result_content(id, content, true)
        } else if cancel.is_cancelled() {
            unknown()
        } else if handler.is_some()
            && let Some((raw, len)) = &unparsed
        {
            let mut units = 0;
            let shown: String = raw
                .chars()
                .take_while(|c| {
                    units += c.len_utf16();
                    units <= 200
                })
                .collect();
            err_result(
                id,
                format!(
                    "<tool_use_error>InputValidationError: {name} was called with input that could not be parsed as JSON.\nYou sent (first {} of {len} bytes): {shown}\nCommon causes: unescaped backslashes in file paths (use / or \\\\), unescaped control characters, or truncated output. Retry with valid JSON.</tool_use_error>",
                    shown.encode_utf16().count()
                ),
            )
        } else if let Some(e) = &invalid {
            err_result(
                id,
                format!("<tool_use_error>InputValidationError: {e}</tool_use_error>"),
            )
        } else if !undispatched
            && self.code_only
            && cursor.recovered_code_index == Some(index)
            && name == "exec"
        {
            err_result(
                id,
                "Code Mode admission was lost during recovery; prior effects may have outcome unknown. No code was executed in this attempt. Reconcile those effects before using a fresh cell from a new model request.",
            )
        } else if let Some(h) = handler
            && matches!(name, "exec" | "wait")
        {
            self.call_tool(id, name, called, h, events, (cursor, cancel, None, cell))
                .await?
        } else if let Some(h) = handler {
            nanocode_sync::select! {
                res = self.call_tool(id, name, called, h, events, (cursor, cancel, None, cell)) => res?,
                () = cancel.cancelled() => match self.abandoned(id).await? {
                    Some(settled) => settled,
                    None => {
                        if !cancel.stopped() && !mutated(Mutation::CancelLeavesToolUnsettled) {
                            let c = ToolResultContent::Text(StartedToolCall::REASON.into());
                            self.fact_result_unknown(id, &c, Some(name)).await?;
                        }
                        unknown()
                    }
                },
            }
        } else if self.code_only
            && !matches!(name, "exec" | "wait")
            && cursor
                .template
                .tools
                .iter()
                .any(|t| matches!(t, ClaudeToolSpec::Client(t) if t.name == name))
        {
            err_result(
                id,
                format!(
                    "Direct tool {name} was retired during Code Mode recovery. Its prior outcome is unknown; no handler was invoked in this attempt. Reconcile effects before repeating through exec."
                ),
            )
        } else if self.code_only && self.nested_tools.as_ref().is_some_and(|n| n(name)) {
            let call = if name.contains('-') || name.starts_with(|c: char| c.is_ascii_digit()) {
                format!("use the `tools` entry listed as {name} in `ALL_TOOLS`")
            } else {
                format!("`await tools.{name}(...)`")
            };
            err_result(
                id,
                format!(
                    "{name} is not a top-level tool; no handler was invoked. Only exec and wait are top-level. Call {name} from JavaScript inside exec through the global tools object: {call}."
                ),
            )
        } else {
            err_result(id, unavailable(name, &cursor.template.tools))
        };
        if let ContentBlock::ToolResult {
            content: ToolResultContent::Text(t),
            is_error: Some(true),
            ..
        } = &result
            && t == HOST_CRASHED
            && let Some(block) = super::async_tools::crashed(self, id, name, events, cursor)
        {
            emit_unknown = false;
            result = block;
        }
        let mut deferred = None;
        if let Some(eff) = &effect {
            let comp = eff.completion(&Completed {
                result: &result,
                tasks: self.task_snapshot()?,
                discovered: &self.discovered.get(),
            })?;
            match timing {
                ResultTiming::NextCommit => deferred = Some(comp),
                ResultTiming::Now => self.policy_writes(eff, vec![comp]).await?,
            }
        }
        if emit_unknown {
            self.emit(
                events,
                AgentEventKind::ToolResult,
                json!({"call_id": id, "tool": name, "status": "unknown", "result": HOST_CRASHED, "outcome_unknown": true, "duration_ns": 0, "started_after_ns": null}),
            );
        }
        Ok((result, deferred))
    }
    pub(super) async fn policy_writes(
        &self,
        effect: &Effect<'_>,
        writes: Vec<JournalWrite>,
    ) -> Result<()> {
        effect
            .policy
            .commit_writes(effect.operation.to_owned(), writes, None)
            .await
            .map(drop)
    }
    pub(super) fn course(&self, conv: &Conversation) -> ClaudeCourse {
        ClaudeCourse {
            fallback_latch: conv.fallback_latch.clone(),
            escalated: conv.escalated,
            tool_error_streak: conv.tool_error_streak,
            summary_refused: self.summary_refused.load(Ordering::SeqCst),
        }
    }
    pub(super) fn standing_tasks(&self) -> Result<Option<(bool, Value)>> {
        Ok(self.task_snapshot()?.map(|t| (fresh_tasks(&t), t)))
    }
}
#[cfg(not(nanocode_gates_only))]
pub(super) fn decode_pages<T: serde::de::DeserializeOwned>(
    payloads: Vec<EncodedPayload>,
) -> Result<Vec<T>> {
    payloads
        .into_iter()
        .map(|p| {
            let v = p.decode::<Value>().map_err(provider_error)?;
            drop(p);
            serde_json::from_value(v).map_err(provider_error)
        })
        .collect()
}
pub(super) async fn retain_code_calls(
    policy: Option<&dyn ClaudeExecutionPolicy>,
    conv: &mut Conversation,
    tool_use_id: &str,
    calls: Vec<Value>,
) -> Result<()> {
    #[cfg(nanocode_gates_only)]
    let _ = policy;
    conv.push_code_round(tool_use_id, calls);
    #[cfg(not(nanocode_gates_only))]
    if conv
        .code_call_pages
        .as_ref()
        .is_some_and(|p| p.bytes.is_none())
    {
        materialize_code_calls(policy, conv).await?;
    }
    let mut bytes: u64 = conv.code_calls.iter().map(|r| r.bytes() as u64).sum();
    #[cfg(not(nanocode_gates_only))]
    if let Some(b) = conv.code_call_pages.as_ref().and_then(|p| p.bytes) {
        bytes += b;
    }
    while conv.code_calls_over(bytes) {
        let dropped = {
            #[cfg(not(nanocode_gates_only))]
            if let Some(pages) = conv.code_call_pages.as_mut() {
                let p = policy.ok_or_else(|| {
                    NanocodeError::InvalidRequest(
                        "deferred Claude code rounds need their policy".into(),
                    )
                })?;
                let d = pages.drop_front(p).await?;
                if pages.rounds() == 0 {
                    conv.code_call_pages = None;
                }
                d
            } else {
                conv.code_calls.remove(0).bytes() as u64
            }
            #[cfg(nanocode_gates_only)]
            {
                conv.code_calls.remove(0).bytes() as u64
            }
        };
        bytes = bytes
            .checked_sub(dropped)
            .expect("a dropped code round was counted in the window's bytes");
        conv.code_calls_omitted_rounds = conv.code_calls_omitted_rounds.saturating_add(1);
    }
    Ok(())
}
#[cfg(not(nanocode_gates_only))]
pub(crate) use legacy_paging::CodeCallPages;
#[cfg(not(nanocode_gates_only))]
use legacy_paging::{
    BODY_READS_IN_BUDGET, RECORD_READ_BYTES_PER_VALUE_BYTE, RESTORE_BATCH_GROWTH, TemplatePrompt,
    apply_pages, decode_stored, encode_cursor, encode_snapshot, read_cost, template_record,
};
#[cfg(not(nanocode_gates_only))]
pub(super) use legacy_paging::{
    Paging, StoredRecords, load_paged, materialize_code_calls, prepend_compacted, unpage,
};
#[cfg(not(nanocode_gates_only))]
mod legacy_paging {
    use super::*;
    type RecordFuture<'a, T> =
        crate::transport::layer::BoxFuture<'a, std::result::Result<T, ClaudeError>>;
    const PAGED_VERSION: u32 = 4;
    const PAGED_GROUP_MESSAGES: usize = 16;
    pub(super) const BODY_READS_IN_BUDGET: u64 = 4;
    const RECORDS_KEPT_IN_BUDGET: u64 = 4;
    const RECORDS_STATE: &str = "";
    pub(super) const RESTORE_BATCH_GROWTH: usize = 2;
    pub(super) const RECORD_READ_BYTES_PER_VALUE_BYTE: u64 = 4;
    const RECORD_READ_IN_BUDGET: u64 = 2;
    const fn unskipped(skip: &usize) -> bool {
        *skip == 0
    }
    fn proto_err(e: impl std::fmt::Display) -> ClaudeError {
        ClaudeError::Protocol(e.to_string())
    }
    fn json_bytes(payloads: &[EncodedPayload]) -> u64 {
        payloads
            .iter()
            .filter_map(|p| p.json().ok())
            .map(|j| j.len() as u64)
            .sum()
    }
    fn known_record(
        item: &impl Paged,
        stored: Option<&HashSet<String>>,
    ) -> std::result::Result<EncodedPayload, crate::durability_rt::Error> {
        let r = item
            .record()
            .map_err(crate::durability_rt::Error::InvalidPayload)?;
        Ok(if stored.is_some_and(|s| s.contains(r.key())) {
            r.reference()
        } else {
            r
        })
    }
    pub(super) fn read_cost(bytes: u64, max: u64) -> u64 {
        let capped = bytes
            .saturating_mul(RECORD_READ_BYTES_PER_VALUE_BYTE)
            .min(max / RECORD_READ_IN_BUDGET);
        assert!(
            capped <= max,
            "a record read reserves at most the whole budget"
        );
        capped
    }
    pub(super) fn decode_stored(payloads: Vec<EncodedPayload>) -> Result<Vec<HistoryMessage>> {
        payloads
            .into_iter()
            .map(|p| HistoryMessage::restored_stored(p).map_err(provider_error))
            .collect()
    }
    pub(super) fn apply_pages(conv: &mut Conversation, pages: ContinuationPages) -> Result<()> {
        conv.messages = decode_stored(pages.messages)?.into();
        if let Some(c) = pages.code_calls {
            conv.code_calls = decode_pages(c)?;
        }
        if pages.code_call_pages.is_some() && !conv.code_calls.is_empty() {
            return Err(recovery_error(
                "a paged Claude checkpoint holds both inline and paged code rounds",
            ));
        }
        conv.code_call_pages = pages.code_call_pages;
        if let Some(c) = pages.compacted {
            conv.compacted = decode_pages(c)?;
        }
        if let Some(s) = pages.compacted_pages {
            conv.compacted_pages = Some(s);
        }
        Ok(())
    }
    pub(in crate::agent) fn prepend_compacted(
        conv: &mut Conversation,
        persisted: Vec<EncodedPayload>,
    ) -> Result<()> {
        let mut compacted = decode_stored(persisted)?;
        compacted.append(&mut conv.compacted);
        conv.compacted = compacted;
        conv.compacted_pages = None;
        Ok(())
    }
    #[derive(Clone, Serialize)]
    pub(crate) struct CodeCallPages {
        sequence: Sequence,
        #[serde(skip)]
        len: usize,
        #[serde(skip_serializing_if = "unskipped")]
        skip: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub(super) bytes: Option<u64>,
        #[serde(skip)]
        references: Option<(usize, Arc<[EncodedPayload]>)>,
    }
    impl<'de> Deserialize<'de> for CodeCallPages {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
            #[derive(Deserialize)]
            struct Stored {
                sequence: Sequence,
                #[serde(default)]
                skip: usize,
                #[serde(default)]
                bytes: Option<u64>,
            }
            let s = Stored::deserialize(d)?;
            Self::new(&s.sequence, s.skip, s.bytes).ok_or_else(|| {
                serde::de::Error::custom(format!(
                    "Claude code round pages skip {} of a sequence they do not resume past",
                    s.skip
                ))
            })
        }
    }
    impl PartialEq for CodeCallPages {
        fn eq(&self, o: &Self) -> bool {
            self.sequence == o.sequence && self.skip == o.skip && self.bytes == o.bytes
        }
    }
    impl CodeCallPages {
        pub(crate) fn new(sequence: &Sequence, skip: usize, bytes: Option<u64>) -> Option<Self> {
            let len = sequence.count()?;
            (skip < len).then(|| Self {
                sequence: sequence.clone(),
                len,
                skip,
                bytes,
                references: None,
            })
        }
        pub(in crate::agent) const fn rounds(&self) -> usize {
            self.len - self.skip
        }
        async fn references(
            &mut self,
            policy: &dyn ClaudeExecutionPolicy,
        ) -> Result<(usize, Arc<[EncodedPayload]>)> {
            if let Some((from, refs)) = &self.references
                && *from <= self.skip
            {
                return Ok((*from, Arc::clone(refs)));
            }
            let refs: Arc<[EncodedPayload]> = policy
                .sequence_references(self.sequence.clone(), self.skip)
                .await?
                .into();
            if refs.len() != self.rounds() {
                return Err(recovery_error(format!(
                    "Claude code rounds list {} entries after {}, not {}",
                    refs.len(),
                    self.skip,
                    self.rounds()
                )));
            }
            self.references = Some((self.skip, Arc::clone(&refs)));
            Ok((self.skip, refs))
        }
        async fn loaded(
            &mut self,
            policy: &dyn ClaudeExecutionPolicy,
        ) -> Result<Vec<history::CodeRound>> {
            let (from, refs) = self.references(policy).await?;
            let wanted = refs
                .get(self.skip - from..)
                .expect("cached code round references start at or before the window")
                .to_vec();
            let loaded = load_exact(policy, wanted, "Claude code rounds").await?;
            crate::sim::loaded(loaded.len() as u64, json_bytes(&loaded));
            decode_pages(loaded)
        }
        pub(super) async fn drop_front(
            &mut self,
            policy: &dyn ClaudeExecutionPolicy,
        ) -> Result<u64> {
            assert!(
                self.skip < self.len,
                "a deferred code round remains to drop"
            );
            let held = self
                .bytes
                .expect("deferred code rounds drop only while their bytes are known");
            let (from, refs) = self.references(policy).await?;
            let r = refs
                .get(self.skip - from)
                .expect("cached code round references cover the window")
                .clone();
            let loaded = policy.load_records(vec![r]).await?;
            crate::sim::loaded(loaded.len() as u64, json_bytes(&loaded));
            let [round] =
                <[history::CodeRound; 1]>::try_from(decode_pages(loaded)?).map_err(|r| {
                    recovery_error(format!("loading a code round returned {}", r.len()))
                })?;
            let bytes = round.bytes() as u64;
            self.bytes = Some(held.checked_sub(bytes).ok_or_else(|| {
                recovery_error(format!(
                    "Claude code rounds record {held} bytes, fewer than their round of {bytes}"
                ))
            })?);
            self.skip += 1;
            assert!(
                self.skip <= self.len,
                "a dropped code round was in the window"
            );
            Ok(bytes)
        }
    }
    pub(in crate::agent) async fn materialize_code_calls(
        policy: Option<&dyn ClaudeExecutionPolicy>,
        conv: &mut Conversation,
    ) -> Result<()> {
        let Some(mut pages) = conv.code_call_pages.take() else {
            return Ok(());
        };
        let p = policy.ok_or_else(|| {
            NanocodeError::InvalidRequest("deferred Claude code rounds need their policy".into())
        })?;
        let mut rounds = pages.loaded(p).await?;
        rounds.append(&mut conv.code_calls);
        conv.code_calls = rounds;
        assert!(
            conv.code_call_pages.is_none(),
            "materialized code rounds leave no pages"
        );
        Ok(())
    }
    fn decode_loaded(rec: &EncodedPayload) -> Result<HistoryMessage> {
        HistoryMessage::loaded(rec.json().map_err(provider_error)?).map_err(provider_error)
    }
    pub(in crate::agent) async fn load_paged(
        policy: &dyn ClaudeExecutionPolicy,
        messages: &[&HistoryMessage],
    ) -> Result<Vec<HistoryMessage>> {
        let recs: Vec<_> = messages
            .iter()
            .map(|m| {
                EncodedPayload::from_key(
                    &m.paged_original().expect("only paged messages are loaded"),
                )
            })
            .collect();
        match load_exact(policy, recs.clone(), "paged messages").await {
            Ok(loaded) => loaded.iter().map(decode_loaded).collect(),
            Err(e) if super::facts::missing_record(&e) => {
                let mut kept = Vec::with_capacity(messages.len());
                for (msg, rec) in messages.iter().zip(recs) {
                    match policy.load_records(vec![rec]).await {
                        Ok(loaded) => {
                            let [rec] = <[EncodedPayload; 1]>::try_from(loaded).map_err(|l| {
                                recovery_error(format!(
                                    "loading a paged message returned {}",
                                    l.len()
                                ))
                            })?;
                            kept.push(decode_loaded(&rec)?);
                        }
                        Err(e) if super::facts::missing_record(&e) => kept.push(msg.cleared()),
                        Err(e) => return Err(e),
                    }
                }
                Ok(kept)
            }
            Err(e) => Err(e),
        }
    }
    pub(in crate::agent) async fn unpage(
        conv: &mut Conversation,
        policy: &dyn ClaudeExecutionPolicy,
    ) -> Result<()> {
        for msgs in [conv.messages.vec_mut(), &mut conv.compacted] {
            let paged: Vec<_> = msgs
                .iter()
                .enumerate()
                .filter_map(|(at, m)| m.paged_original().map(|_| at))
                .collect();
            if paged.is_empty() {
                continue;
            }
            let refs: Vec<_> = paged.iter().map(|&at| &msgs[at]).collect();
            for (at, msg) in paged.into_iter().zip(load_paged(policy, &refs).await?) {
                msgs[at] = msg;
            }
        }
        Ok(())
    }
    #[derive(Serialize)]
    struct PagedConversation {
        messages: Sequence,
        code_calls: Sequence,
        #[serde(skip_serializing_if = "unskipped")]
        code_calls_skip: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        code_calls_bytes: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        compacted: Option<Sequence>,
        #[serde(skip_serializing_if = "Option::is_none")]
        paged: Option<Sequence>,
        #[serde(skip_serializing_if = "Option::is_none")]
        admitted_base: Option<EncodedPayload>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        admitted_tool_ids: Vec<Arc<str>>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        unadmitted_tool_ids: Vec<Arc<str>>,
    }
    #[derive(Serialize)]
    struct PagedSnapshot<'a> {
        provider: &'a str,
        version: u32,
        #[serde(flatten)]
        conversation: PagedConversation,
        #[serde(skip_serializing_if = "Option::is_none")]
        instructions: Option<EncodedPayload>,
        #[serde(skip_serializing_if = "Option::is_none")]
        template: Option<EncodedPayload>,
        snapshot: &'a RawValue,
    }
    #[derive(Serialize)]
    struct PagedCursor<'a> {
        version: u32,
        #[serde(flatten)]
        conversation: PagedConversation,
        pending: Sequence,
        template: EncodedPayload,
        cursor: &'a RawValue,
    }
    #[derive(Serialize)]
    struct AdmittedBase<'a> {
        ids: &'a BTreeSet<&'a str>,
    }
    struct Detached {
        messages: Vec<HistoryMessage>,
        code_calls: Vec<history::CodeRound>,
        code_calls_omitted: u64,
        code_call_pages: Option<CodeCallPages>,
        compacted: Vec<HistoryMessage>,
        compacted_pages: Option<Sequence>,
        admitted_tool_ids: history::AdmittedIds,
    }
    impl Detached {
        fn take(c: &mut Conversation) -> Self {
            Self {
                messages: take(&mut c.messages).into_vec(),
                code_calls: take(&mut c.code_calls),
                code_calls_omitted: c.code_calls_omitted_rounds,
                code_call_pages: c.code_call_pages.take(),
                compacted: take(&mut c.compacted),
                compacted_pages: c.compacted_pages.take(),
                admitted_tool_ids: take(&mut c.admitted_tool_ids),
            }
        }
        fn restore(self, c: &mut Conversation) {
            c.messages = self.messages.into();
            c.code_calls = self.code_calls;
            c.code_call_pages = self.code_call_pages;
            c.compacted = self.compacted;
            c.compacted_pages = self.compacted_pages;
            c.admitted_tool_ids = self.admitted_tool_ids;
        }
        fn page(
            &mut self,
            records: &mut Vec<EncodedPayload>,
            paging: &mut Paging,
            settled: bool,
        ) -> Result<PagedConversation> {
            let unchanged = paging.messages.unchanged(&self.messages, 0);
            let admitted_base = paging.tools.update(
                &paging.messages.items,
                &self.messages,
                unchanged,
                &self.admitted_tool_ids,
                settled,
            )?;
            records.extend(admitted_base.clone());
            let stored = paging.stored.as_ref();
            let (code_calls, code_calls_skip) = paging.code_calls.page(
                &self.code_calls,
                self.code_calls_omitted,
                self.code_call_pages.as_ref(),
                records,
                stored,
            )?;
            let code_calls_bytes = (crate::formats::writes(crate::formats::CODE_CALL_PAGES)
                && (!self.code_calls.is_empty() || self.code_call_pages.is_some()))
            .then(|| {
                let held: u64 = self.code_calls.iter().map(|r| r.bytes() as u64).sum();
                match &self.code_call_pages {
                    Some(p) => p.bytes.map(|b| b + held),
                    None => Some(held),
                }
            })
            .flatten();
            let groups = paged_groups(&self.messages);
            let paged = if groups.is_empty() {
                paging.paged = Pages::default();
                None
            } else {
                let u = paging.paged.unchanged(&groups, 0);
                Some(paging.paged.page(&groups, 0, u, records, stored)?)
            };
            Ok(PagedConversation {
                messages: paging
                    .messages
                    .page(&self.messages, 0, unchanged, records, stored)?,
                code_calls,
                code_calls_skip,
                code_calls_bytes,
                compacted: page_compacted(
                    &mut paging.compacted,
                    &mut self.compacted,
                    &mut self.compacted_pages,
                    records,
                    stored,
                )?,
                paged,
                admitted_base: admitted_base.as_ref().map(EncodedPayload::reference),
                admitted_tool_ids: paging.tools.recent.iter().cloned().collect(),
                unadmitted_tool_ids: paging.tools.unadmitted.iter().cloned().collect(),
            })
        }
    }
    #[derive(Default)]
    enum BaseRecord {
        #[default]
        Stale,
        Empty,
        Encoded(EncodedPayload),
    }
    #[derive(Default)]
    struct ToolIds {
        epoch: u64,
        seen: usize,
        mark: usize,
        listed: HashMap<Arc<str>, u32>,
        recent: BTreeSet<Arc<str>>,
        unadmitted: BTreeSet<Arc<str>>,
        base: BaseRecord,
        dropped: Vec<Arc<str>>,
    }
    impl ToolIds {
        fn unlisted(&mut self, id: &str, admitted: &history::AdmittedIds) {
            match admitted.position(id) {
                Some(p) if p < self.mark => self.base = BaseRecord::Stale,
                Some(_) => {
                    self.recent.insert(id.into());
                }
                None => {
                    self.unadmitted.remove(id);
                }
            }
        }
        fn list_msg(&mut self, msg: &HistoryMessage, admitted: &history::AdmittedIds) {
            for id in &history::tool_use_ids(msg) {
                let id = id.as_str();
                if let Some(c) = self.listed.get_mut(id) {
                    *c += 1;
                    continue;
                }
                self.listed.insert(id.into(), 1);
                if let Some(pos) = admitted.position(id) {
                    self.recent.remove(id);
                    if pos < self.mark {
                        self.base = BaseRecord::Stale;
                    }
                } else {
                    self.unadmitted.insert(id.into());
                }
            }
        }
        fn update(
            &mut self,
            old: &[HistoryMessage],
            new: &[HistoryMessage],
            unchanged: usize,
            admitted: &history::AdmittedIds,
            settled: bool,
        ) -> Result<Option<EncodedPayload>> {
            if self.epoch != admitted.epoch() || self.seen > admitted.len() {
                *self = Self {
                    epoch: admitted.epoch(),
                    mark: admitted.len(),
                    ..Self::default()
                };
                for m in &old[..unchanged] {
                    self.list_msg(m, admitted);
                }
            }
            for m in &old[unchanged..] {
                for id in history::tool_use_ids(m) {
                    if let Some(c) = self.listed.get_mut(id.as_str()).filter(|c| **c > 0) {
                        *c -= 1;
                        if *c == 0 {
                            self.dropped.push(id.into());
                        }
                    }
                }
            }
            for m in &new[unchanged..] {
                self.list_msg(m, admitted);
            }
            for id in take(&mut self.dropped) {
                if self.listed.get(&id) == Some(&0) {
                    self.listed.remove(&id);
                    self.unlisted(&id, admitted);
                }
            }
            assert!(self.dropped.is_empty(), "every dropped tool id is settled");
            for id in admitted.since(self.seen) {
                if self.listed.contains_key(id) {
                    self.unadmitted.remove(id);
                } else {
                    self.unlisted(id, admitted);
                }
            }
            self.seen = admitted.len();
            if settled {
                assert!(
                    admitted.len() >= self.mark,
                    "a settled mark never moves back"
                );
                self.mark = admitted.len();
                if !self.recent.is_empty() {
                    self.recent.clear();
                    self.base = BaseRecord::Stale;
                }
                assert!(self.recent.is_empty(), "a settle leaves no recent tool ids");
            }
            if matches!(self.base, BaseRecord::Stale) {
                let ids: BTreeSet<_> = admitted
                    .before(self.mark)
                    .filter(|id| !self.listed.contains_key(*id))
                    .collect();
                self.base = if ids.is_empty() {
                    BaseRecord::Empty
                } else {
                    BaseRecord::Encoded(
                        EncodedPayload::encode(&AdmittedBase { ids: &ids })
                            .map_err(provider_error)?,
                    )
                };
            }
            Ok(match &self.base {
                BaseRecord::Encoded(r) => Some(r.clone()),
                BaseRecord::Stale | BaseRecord::Empty => None,
            })
        }
    }
    #[derive(Serialize)]
    pub(super) struct TemplatePrompt<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        pub(super) system: Option<&'a Arc<Value>>,
        #[serde(skip_serializing_if = "<[_]>::is_empty")]
        pub(super) tools: &'a [ClaudeToolSpec],
    }
    pub(in crate::agent) struct StoredRecords {
        policy: Arc<dyn ClaudeExecutionPolicy>,
        budget: nanocode_sync::Budget,
        kept: crate::durability_rt::RecordCache,
        hits: AtomicU64,
        spilled: AtomicBool,
    }
    impl StoredRecords {
        pub(in crate::agent) fn new(
            policy: Arc<dyn ClaudeExecutionPolicy>,
            budget: nanocode_sync::Budget,
        ) -> Self {
            let max = budget
                .bytes_max()
                .expect("stored records read under a bounded budget");
            let cap =
                usize::try_from(max / RECORDS_KEPT_IN_BUDGET).expect("a budget share fits usize");
            let kept = crate::durability_rt::RecordCache::new(cap)
                .expect("a record cache needs no I/O")
                .with_memory_budget(budget.clone());
            Self {
                policy,
                budget,
                kept,
                hits: AtomicU64::new(0),
                spilled: AtomicBool::new(false),
            }
        }
        fn bytes_max(&self) -> u64 {
            self.budget
                .bytes_max()
                .expect("stored records read under a bounded budget")
        }
    }
    impl crate::RecordSource for StoredRecords {
        fn batch_bytes(&self) -> u64 {
            self.bytes_max() / BODY_READS_IN_BUDGET / RECORD_READ_BYTES_PER_VALUE_BYTE
        }
        fn hold(&self, bytes: u64) -> RecordFuture<'_, crate::Hold> {
            Box::pin(async move {
                let held = self.budget.reserve(bytes).await.map_err(proto_err)?;
                assert_eq!(held.bytes(), bytes, "a chunk hold reserves its bytes");
                Ok(Box::new(held) as crate::Hold)
            })
        }
        fn read(&self, keys: Vec<Arc<str>>, bytes: u64) -> RecordFuture<'_, crate::RecordBatch> {
            Box::pin(async move {
                let wanted = keys.len();
                let mut recs = if self.spilled.load(Ordering::Acquire) {
                    vec![None; wanted]
                } else {
                    let ks: Vec<_> = keys.iter().map(|k| k.to_string()).collect();
                    let kept = self.kept.get(RECORDS_STATE, &ks);
                    assert_eq!(kept.len(), ks.len(), "a kept lookup answers every key");
                    self.hits
                        .fetch_add(kept.iter().flatten().count() as u64, Ordering::AcqRel);
                    kept
                };
                let missing: Vec<_> = keys
                    .iter()
                    .zip(&recs)
                    .filter_map(|(k, r)| r.is_none().then(|| Arc::clone(k)))
                    .collect();
                if missing.is_empty() {
                    let records: Vec<_> = recs.into_iter().flatten().collect();
                    assert_eq!(records.len(), wanted, "kept records answer every key");
                    return Ok(crate::RecordBatch {
                        records,
                        hold: Box::new(()),
                    });
                }
                let kept_bytes: u64 = recs.iter().flatten().map(|r| r.len() as u64).sum();
                let miss_bytes = bytes.saturating_sub(kept_bytes);
                let mut hold = self
                    .budget
                    .reserve(read_cost(miss_bytes, self.bytes_max()))
                    .await
                    .map_err(proto_err)?;
                let loaded = self
                    .policy
                    .load_records(
                        missing
                            .iter()
                            .map(|k| EncodedPayload::from_key(k))
                            .collect(),
                    )
                    .await
                    .map_err(proto_err)?;
                let loaded: Vec<_> = loaded
                    .iter()
                    .map(EncodedPayload::shared_json)
                    .collect::<std::result::Result<_, _>>()
                    .map_err(proto_err)?;
                assert_eq!(
                    loaded.len(),
                    missing.len(),
                    "a record read returns every key it was given"
                );
                if !self.spilled.load(Ordering::Acquire) {
                    let batch = || {
                        missing
                            .iter()
                            .zip(&loaded)
                            .map(|(k, r)| (k.to_string(), Arc::clone(r)))
                            .collect::<Vec<_>>()
                    };
                    if !self.kept.put_whole(RECORDS_STATE, batch())
                        && (self.hits.swap(0, Ordering::AcqRel) == 0
                            || !self.kept.put_whole(RECORDS_STATE, batch()))
                    {
                        self.spilled.store(true, Ordering::Release);
                    }
                }
                let mut it = loaded.into_iter();
                for slot in recs.iter_mut().filter(|s| s.is_none()) {
                    *slot = it.next();
                }
                assert!(it.next().is_none(), "every loaded record fills a slot");
                let records: Vec<_> = recs.into_iter().flatten().collect();
                assert_eq!(records.len(), wanted, "a record read returns every key");
                hold.shrink(miss_bytes.min(hold.bytes()));
                Ok(crate::RecordBatch {
                    records,
                    hold: Box::new(hold),
                })
            })
        }
    }
    trait Paged: Clone {
        fn same(&self, other: &Self) -> bool;
        fn record(&self) -> serde_json::Result<EncodedPayload>;
        fn committed(&self) {}
    }
    impl Paged for HistoryMessage {
        fn same(&self, o: &Self) -> bool {
            self.ptr_eq(o)
        }
        fn record(&self) -> serde_json::Result<EncodedPayload> {
            Self::record(self)
        }
        fn committed(&self) {
            Self::committed(self);
        }
    }
    impl Paged for history::CodeRound {
        fn same(&self, o: &Self) -> bool {
            self.ptr_eq(o)
        }
        fn record(&self) -> serde_json::Result<EncodedPayload> {
            Self::record(self)
        }
    }
    #[derive(Clone)]
    struct PagedGroup(
        Arc<(
            Vec<(usize, HistoryMessage)>,
            std::sync::OnceLock<EncodedPayload>,
        )>,
    );
    #[derive(Serialize)]
    struct PagedRecord<'a> {
        entries: Vec<(usize, &'a [(usize, u64)], &'a RawValue)>,
    }
    fn paged_groups(messages: &[HistoryMessage]) -> Vec<PagedGroup> {
        let mut groups: Vec<Vec<(usize, HistoryMessage)>> = Vec::new();
        for (at, m) in messages.iter().enumerate() {
            if m.paged_parts().is_none() {
                continue;
            }
            match groups.last_mut() {
                Some(g)
                    if g.first().map(|(f, _)| f / PAGED_GROUP_MESSAGES)
                        == Some(at / PAGED_GROUP_MESSAGES) =>
                {
                    g.push((at, m.clone()));
                }
                _ => groups.push(vec![(at, m.clone())]),
            }
        }
        groups.pop();
        groups
            .into_iter()
            .map(|e| PagedGroup(Arc::new((e, std::sync::OnceLock::new()))))
            .collect()
    }
    impl Paged for PagedGroup {
        fn same(&self, o: &Self) -> bool {
            Arc::ptr_eq(&self.0, &o.0)
                || (self.0.0.len() == o.0.0.len()
                    && self
                        .0
                        .0
                        .iter()
                        .zip(&o.0.0)
                        .all(|((a, m), (oa, om))| a == oa && m.ptr_eq(om)))
        }
        fn record(&self) -> serde_json::Result<EncodedPayload> {
            if let Some(r) = self.0.1.get() {
                return Ok(r.clone());
            }
            let parts: Vec<_> = self
                .0
                .0
                .iter()
                .map(|(at, m)| {
                    let (res, clr) = m.paged_parts().expect("a paged group holds paged messages");
                    Ok((
                        *at,
                        res,
                        serde_json::from_str::<&RawValue>(&clr)?.to_owned(),
                    ))
                })
                .collect::<serde_json::Result<_>>()?;
            let json = serde_json::to_string(&PagedRecord {
                entries: parts.iter().map(|(at, r, c)| (*at, &**r, &**c)).collect(),
            })?;
            Ok(self
                .0
                .1
                .get_or_init(|| EncodedPayload::from_json(json.into()))
                .clone())
        }
    }
    struct Pages<T> {
        items: Vec<T>,
        log: SequenceLog,
        released: usize,
    }
    impl<T> Default for Pages<T> {
        fn default() -> Self {
            Self {
                items: Vec::new(),
                log: SequenceLog::default(),
                released: 0,
            }
        }
    }
    impl<T: Paged> Pages<T> {
        fn unchanged(&self, items: &[T], base: usize) -> usize {
            self.items
                .iter()
                .zip(items)
                .take_while(|(a, b)| a.same(b))
                .count()
                .min(self.log.len() - base)
        }
        fn page(
            &mut self,
            items: &[T],
            base: usize,
            unchanged: usize,
            records: &mut Vec<EncodedPayload>,
            stored: Option<&HashSet<String>>,
        ) -> Result<Sequence> {
            self.log
                .sync_known(
                    base + unchanged,
                    items[unchanged..].iter().map(|i| known_record(i, stored)),
                    stored,
                )
                .map_err(provider_error)?;
            self.items.truncate(unchanged);
            self.released = self.released.min(unchanged);
            self.items.extend_from_slice(&items[unchanged..]);
            records.extend(self.log.frontier().cloned());
            Ok(self.log.sequence())
        }
        fn committed(&mut self) -> std::ops::Range<usize> {
            let committed = self.released..self.items.len();
            self.items[committed.clone()].iter().for_each(T::committed);
            self.released = self.items.len();
            self.log.release();
            committed
        }
    }
    #[derive(Default)]
    struct RoundPages {
        pages: Pages<history::CodeRound>,
        omitted: u64,
        skip: usize,
        deferred: usize,
        adopted: Option<Sequence>,
    }
    impl RoundPages {
        fn adopt(pages: Option<&CodeCallPages>, omitted: u64) -> Result<Self> {
            let Some(p) = pages else {
                return Ok(Self {
                    omitted,
                    ..Self::default()
                });
            };
            let log = SequenceLog::resume(&p.sequence)
                .ok_or_else(|| provider_error("Claude code round pages are not resumable"))?;
            assert_eq!(
                log.len(),
                p.len,
                "a resumed code round log holds its entries"
            );
            Ok(Self {
                pages: Pages {
                    items: Vec::new(),
                    log,
                    released: 0,
                },
                omitted,
                skip: p.skip,
                deferred: p.rounds(),
                adopted: Some(p.sequence.clone()),
            })
        }
        fn page(
            &mut self,
            rounds: &[history::CodeRound],
            omitted: u64,
            pages: Option<&CodeCallPages>,
            records: &mut Vec<EncodedPayload>,
            stored: Option<&HashSet<String>>,
        ) -> Result<(Sequence, usize)> {
            let forgot = omitted
                .checked_sub(self.omitted)
                .and_then(|d| usize::try_from(d).ok())
                .filter(|&d| d <= self.deferred + self.pages.items.len())
                .is_some_and(|dropped| {
                    let def = dropped.min(self.deferred);
                    let held = dropped - def;
                    self.deferred -= def;
                    self.pages.items.drain(..held);
                    self.pages.released = self.pages.released.saturating_sub(held);
                    self.skip += dropped;
                    self.omitted = omitted;
                    true
                });
            let adopted = pages
                .is_none_or(|p| self.adopted.as_ref() == Some(&p.sequence) && self.skip == p.skip);
            if !forgot || !adopted || self.deferred != pages.map_or(0, CodeCallPages::rounds) {
                *self = Self::adopt(pages, omitted)?;
            }
            let mut base = self.skip + self.deferred;
            if base + self.pages.unchanged(rounds, base) < self.pages.log.floor() {
                assert!(
                    pages.is_none(),
                    "an adopted code round log starts past its floor"
                );
                *self = Self::adopt(None, omitted)?;
                base = 0;
            }
            let unchanged = self.pages.unchanged(rounds, base);
            let seq = self.pages.page(rounds, base, unchanged, records, stored)?;
            assert_eq!(
                self.pages.log.len(),
                base + rounds.len(),
                "a paged code round log ends with its rounds"
            );
            Ok((seq, self.skip))
        }
    }
    fn page_compacted(
        log: &mut SequenceLog,
        tail: &mut Vec<HistoryMessage>,
        pages: &mut Option<Sequence>,
        records: &mut Vec<EncodedPayload>,
        stored: Option<&HashSet<String>>,
    ) -> Result<Option<Sequence>> {
        if tail.is_empty() && pages.is_none() {
            return Ok(None);
        }
        let base = pages.take().unwrap_or_default();
        if log.sequence() != base {
            *log = SequenceLog::resume(&base).ok_or_else(|| {
                provider_error("Claude compacted history pages are not resumable")
            })?;
        }
        log.sync_known(
            log.len(),
            tail.drain(..).map(|i| known_record(&i, stored)),
            stored,
        )
        .map_err(provider_error)?;
        records.extend(log.frontier().cloned());
        let seq = log.sequence();
        *pages = Some(seq.clone());
        Ok(Some(seq))
    }
    #[derive(Default)]
    pub(in crate::agent) struct Paging {
        paged: Pages<PagedGroup>,
        messages: Pages<HistoryMessage>,
        code_calls: RoundPages,
        compacted: SequenceLog,
        pending: Pages<HistoryMessage>,
        tools: ToolIds,
        template: Option<Arc<EncodedTemplate>>,
        pub(super) pooled: Option<String>,
        stored: Option<HashSet<String>>,
    }
    impl Paging {
        pub(super) fn stored(&mut self, policy: Option<&dyn ClaudeExecutionPolicy>) {
            if let Some(s) = policy.and_then(ClaudeExecutionPolicy::take_stored_records) {
                self.stored = Some(s);
            }
        }
        pub(super) fn committed(&mut self, index_only: bool) {
            self.stored = None;
            let messages = self.messages.committed();
            self.code_calls.pages.committed();
            self.compacted.release();
            if let Some(log) = self.compacted.forget_sealed() {
                self.compacted = log;
            }
            let pending = self.pending.committed();
            self.paged.committed();
            if index_only {
                self.messages.items[messages]
                    .iter()
                    .chain(&self.pending.items[pending])
                    .for_each(HistoryMessage::index_only);
                self.messages
                    .items
                    .iter()
                    .chain(&self.pending.items)
                    .for_each(|m| m.load(None));
            }
        }
    }
    struct EncodedTemplate {
        system: Option<Arc<Value>>,
        tools: Vec<ClaudeToolSpec>,
        record: EncodedPayload,
    }
    pub(super) fn template_record(
        prompt: &TemplatePrompt<'_>,
        paging: &mut Paging,
    ) -> Result<EncodedPayload> {
        static LAST: std::sync::LazyLock<nanocode_sync::Atom<Option<Arc<EncodedTemplate>>>> =
            std::sync::LazyLock::new(nanocode_sync::Atom::default);
        let matches = |t: &EncodedTemplate| {
            let sys = match (&t.system, prompt.system) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
                (a, b) => a.is_none() && b.is_none(),
            };
            sys && t.tools.as_slice() == prompt.tools
        };
        if let Some(t) = &paging.template
            && matches(t)
        {
            return Ok(t.record.clone());
        }
        let t = match LAST.read(Clone::clone).filter(|l| matches(l)) {
            Some(l) => l,
            None => {
                let t = Arc::new(EncodedTemplate {
                    system: prompt.system.cloned(),
                    tools: prompt.tools.to_vec(),
                    record: EncodedPayload::encode(prompt).map_err(provider_error)?,
                });
                LAST.update(|l| *l = Some(Arc::clone(&t)));
                t
            }
        };
        let rec = t.record.clone();
        paging.template = Some(t);
        Ok(rec)
    }
    pub(super) fn encode_snapshot(
        snap: &mut Snapshot,
        paged: bool,
        paging: &mut Paging,
    ) -> Result<EncodedState> {
        if !paged {
            return inline_state(&*snap);
        }
        let mut detached = Detached::take(&mut snap.conversation);
        let encoded = (|| {
            let mut records = Vec::new();
            let conversation = detached.page(&mut records, paging, true)?;
            let instructions = snap
                .context
                .as_ref()
                .filter(|_| snap.lineage.as_ref().is_none_or(|l| l.depth == 0))
                .and_then(|c| c.text.as_deref())
                .map(EncodedPayload::encode)
                .transpose()
                .map_err(provider_error)?;
            let template = snap
                .context
                .as_ref()
                .and_then(|c| c.prefix.as_ref())
                .map(|p| {
                    let t = template_record(
                        &TemplatePrompt {
                            system: p.system.as_ref(),
                            tools: &p.tools,
                        },
                        paging,
                    )?;
                    crate::durability::keep_prefix(t.key(), p);
                    Ok::<_, NanocodeError>(t)
                })
                .transpose()?;
            let inner = to_raw_value(&*snap).map_err(provider_error)?;
            let json = to_raw_value(&PagedSnapshot {
                provider: &snap.provider,
                version: PAGED_VERSION,
                conversation,
                instructions: instructions.as_ref().map(EncodedPayload::reference),
                template: template.as_ref().map(EncodedPayload::reference),
                snapshot: &inner,
            })
            .map_err(provider_error)?;
            records.extend(instructions);
            records.extend(template.filter(|t| paging.pooled.as_deref() != Some(t.key())));
            Ok(EncodedState { json, records })
        })();
        detached.restore(&mut snap.conversation);
        encoded
    }
    pub(super) fn encode_cursor(
        cursor: &mut Cursor,
        paged: bool,
        paging: &mut Paging,
    ) -> Result<EncodedState> {
        let shared = cursor
            .snapshot
            .conversation
            .messages
            .iter()
            .zip(&cursor.pending)
            .take_while(|(c, p)| c.ptr_eq(p))
            .count();
        let base = u32::try_from(shared).ok().filter(|&b| b > 0);
        let skipped = base.map_or(0, |_| shared);
        assert!(
            skipped <= cursor.pending.len(),
            "a pending base is a prefix of the pending list"
        );
        assert!(
            skipped <= cursor.snapshot.conversation.messages.len(),
            "a pending base is a prefix of the conversation"
        );
        let pending = take(&mut cursor.pending);
        let unshared = pending.get(skipped..).unwrap_or_default();
        cursor.pending_base = base;
        let encoded = if paged {
            let mut detached = Detached::take(&mut cursor.snapshot.conversation);
            let (system, tools) = (
                cursor.template.system.take(),
                take(&mut cursor.template.tools),
            );
            let res = (|| {
                let mut records = Vec::new();
                let conversation = detached.page(&mut records, paging, false)?;
                let u = paging.pending.unchanged(unshared, 0);
                let pending =
                    paging
                        .pending
                        .page(unshared, 0, u, &mut records, paging.stored.as_ref())?;
                let template = template_record(
                    &TemplatePrompt {
                        system: system.as_ref(),
                        tools: &tools,
                    },
                    paging,
                )?;
                let inner = to_raw_value(&*cursor).map_err(provider_error)?;
                let json = to_raw_value(&PagedCursor {
                    version: PAGED_VERSION,
                    conversation,
                    pending,
                    template: template.reference(),
                    cursor: &inner,
                })
                .map_err(provider_error)?;
                if paging.pooled.as_deref() != Some(template.key()) {
                    records.push(template);
                }
                Ok(EncodedState { json, records })
            })();
            detached.restore(&mut cursor.snapshot.conversation);
            (cursor.template.system, cursor.template.tools) = (system, tools);
            res
        } else {
            cursor.pending = unshared.to_vec().into();
            inline_state(&*cursor)
        };
        cursor.pending = pending;
        cursor.pending_base = None;
        encoded
    }
}
fn settlement_of(result: &Result<TurnResult>, last: Option<&HistoryMessage>) -> Result<Settlement> {
    Ok(match result {
        Ok(r) => Settlement::Complete(turn_output(r, last)?),
        Err(NanocodeError::TurnCancelled) => Settlement::Cancel,
        Err(e @ NanocodeError::TurnStopped) => Settlement::FailAttempt(e.to_string()),
        Err(NanocodeError::Response(e)) if e.retryable() => Settlement::FailAttempt(e.to_string()),
        Err(e) => Settlement::Fail(e.to_string()),
    })
}
fn turn_output(result: &TurnResult, last: Option<&HistoryMessage>) -> Result<Box<RawValue>> {
    let msg = result.final_message();
    let rec = last
        .filter(|m| {
            m.role() == Role::Assistant
                && !msg.is_empty()
                && m.view()
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>()
                    == msg
        })
        .map(HistoryMessage::record)
        .transpose()
        .map_err(provider_error)?;
    #[derive(Serialize)]
    struct Output<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        final_message: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        final_record: Option<&'a str>,
        usage: Option<&'a TurnUsage>,
    }
    to_raw_value(&Output {
        final_message: rec.is_none().then_some(msg),
        final_record: rec.as_ref().map(EncodedPayload::key),
        usage: result.usage(),
    })
    .map_err(provider_error)
}
pub(super) fn replay(operation: String, output: Value) -> Result<TurnResult> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Output {
        final_message: String,
        usage: Option<TurnUsage>,
    }
    let out: Output = serde_json::from_value(output).map_err(recovery_error)?;
    Ok(TurnResult::from_backend(
        Some(operation),
        out.final_message,
        out.usage,
        None,
    ))
}
pub(super) fn candidate_id(kind: &str) -> String {
    format!("claude-{kind}-{}", nanocode_platform::uuid_v4())
}
pub(super) fn recovery_error(error: impl std::fmt::Display) -> NanocodeError {
    NanocodeError::execution_policy_with_disposition(
        "Claude recovery",
        nanocode_agent_core::ExecutionPolicyDisposition::Reopen,
        provider_error(error),
    )
}
pub fn rewind_checkpoint(
    source_session_id: &str,
    previous: Option<Value>,
    latest: Value,
) -> Result<Value> {
    let latest = Snapshot::decode(latest)?;
    let source_lineage = latest
        .lineage
        .clone()
        .unwrap_or_else(|| Lineage::root(source_session_id));
    if latest.conversation.pending_continuation {
        return Err(unsupported(
            "conversation rewind refuses a pending tool/provider continuation",
        ));
    }
    let mut selected = match previous {
        Some(v) => Snapshot::decode(v)?,
        None => Snapshot {
            model: latest.model.clone(),
            workspace: latest.workspace.clone(),
            effort: latest.effort,
            thinking_disabled: latest.thinking_disabled,
            fast_mode: latest.fast_mode,
            ..Snapshot::default()
        },
    };
    if selected.conversation.pending_continuation {
        return Err(unsupported(
            "selected checkpoint has a pending tool/provider continuation",
        ));
    }
    let c = &mut selected.conversation;
    c.admitted_tool_ids
        .extend(latest.conversation.admitted_tool_ids);
    let rewind = "This conversation was explicitly rewound into a new session. External effects from discarded turns may still exist; reconcile their current state before repeating any action. Historical tool calls must not be replayed.".to_owned();
    for notice in latest
        .conversation
        .recovery_notices
        .into_iter()
        .chain([rewind])
    {
        if !c.recovery_notices.contains(&notice) {
            c.recovery_notices.push(notice);
        }
    }
    c.lifecycle_started = false;
    c.fallback_latch = FallbackLatch::Main;
    (c.container, c.previous_message_id) = (None, None);
    selected.lineage = Some(Lineage::child_of(
        &source_lineage,
        source_session_id,
        Origin::Branch,
    ));
    selected.conversation_id = None;
    serde_json::to_value(selected).map_err(provider_error)
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeCheckpointView {
    pub model: Option<ModelSelection>,
    pub workspace: Option<String>,
    pub lineage: Option<Lineage>,
    pub transcript: Vec<TranscriptItem>,
}
pub fn decode_checkpoint(checkpoint: Value) -> Result<ClaudeCheckpointView> {
    serde_json::from_value::<Snapshot>(checkpoint)
        .map_err(|e| invalid_cp(e.to_string()))?
        .validated()?
        .view()
}
#[cfg(not(nanocode_gates_only))]
pub fn checkpoint_thinking(checkpoint: &Value) -> Result<Thinking> {
    if checkpoint.get("provider").and_then(Value::as_str) != Some("claude")
        || checkpoint.get("version").and_then(Value::as_u64) != Some(1)
    {
        return Err(invalid_cp("unsupported Claude checkpoint version/provider"));
    }
    let model = match checkpoint.get("model") {
        None | Some(Value::Null) => None,
        Some(m) => Some(
            m.as_str()
                .ok_or_else(|| invalid_cp("checkpoint model must be a string"))?,
        ),
    }
    .filter(|m| !m.trim().is_empty())
    .ok_or_else(|| invalid_cp("checkpoint records no Claude model"))?;
    let effort = match checkpoint.get("effort") {
        None | Some(Value::Null) => None,
        Some(e) => Some(crate::Effort::deserialize(e).map_err(|e| invalid_cp(e.to_string()))?),
    };
    let thinking_disabled = match checkpoint.get("thinking_disabled") {
        None => false,
        Some(d) => bool::deserialize(d).map_err(|e| invalid_cp(e.to_string()))?,
    };
    Ok(if effort.is_none() && !thinking_disabled {
        ModelSelection::new(HarnessFamily::Claude, model.to_owned()).default_thinking()
    } else {
        effort_thinking(effort)
    })
}
pub fn session_checkpoint(
    session_id: &str,
    lineage: Lineage,
    checkpoint: Value,
) -> Result<SessionCheckpoint> {
    let mut snapshot = Snapshot::decode(checkpoint)?;
    let model = snapshot
        .model
        .clone()
        .filter(|m| !m.trim().is_empty())
        .ok_or_else(|| invalid_cp("checkpoint records no Claude model"))?;
    let conversation_id = snapshot
        .conversation_id
        .clone()
        .unwrap_or_else(|| session_id.to_owned());
    snapshot.lineage = Some(lineage.clone());
    let policy = NativePolicy {
        context_window_tokens: default_context_window_tokens(&model),
        max_tokens: None,
        effort: snapshot.effort,
        adaptive_thinking: snapshot.effort.is_some(),
        thinking_disabled: snapshot.thinking_disabled,
        automatic_cache: false,
        cache_one_hour: false,
        keep_thinking: false,
        fast_mode: snapshot.fast_mode,
        message_diagnostics: false,
        auto_compact_window_tokens: None,
        model,
    };
    ClaudeBoundary {
        snapshot: Arc::new(snapshot),
        policy,
        session_id: session_id.to_owned(),
        lineage,
        conversation_id,
    }
    .checkpoint()
}
pub fn decode_session_checkpoint(checkpoint: &SessionCheckpoint) -> Result<ClaudeCheckpointView> {
    checkpoint.validate()?;
    checkpoint.require_family(HarnessFamily::Claude)?;
    let stored: NativeChildState = checkpoint
        .payload()
        .decode()
        .map_err(|e| invalid_cp(e.to_string()))?;
    let mut view = stored.snapshot.validated()?.view()?;
    view.model = Some(checkpoint.model());
    view.lineage = Some(checkpoint.lineage().clone());
    Ok(view)
}
fn unavailable(name: &str, tools: &[ClaudeToolSpec]) -> String {
    let offered: Vec<_> = tools
        .iter()
        .filter_map(|t| match t {
            ClaudeToolSpec::Client(t) => Some(t.name.as_str()),
            ClaudeToolSpec::Server(_) => None,
        })
        .collect();
    let hint = match name {
        "Grep" | "Glob" if !offered.contains(&"Bash") => format!(". {name} is disabled for this session."),
        "Grep" => ". Grep is not available in this session \u{2014} search file contents with `grep` via the Bash tool instead.".to_owned(),
        "Glob" => ". Glob is not available in this session \u{2014} find files with `find` via the Bash tool instead.".to_owned(),
        _ => match offered.iter().filter(|t| t.eq_ignore_ascii_case(name)).collect::<Vec<_>>()[..] {
            [tool] => format!(". Tool names are case-sensitive: call {tool} instead."),
            _ => String::new(),
        },
    };
    format!("<tool_use_error>Error: No such tool available: {name}{hint}</tool_use_error>")
}
#[cfg(not(target_family = "wasm"))]
fn fresh_tasks(tasks: &Value) -> bool {
    crate::tools::tasks::ClaudeTasks::new()
        .snapshot()
        .is_ok_and(|f| f == *tasks)
}
#[cfg(target_family = "wasm")]
const fn fresh_tasks(_: &Value) -> bool {
    true
}
