use std::collections::{BTreeMap, BTreeSet, HashMap};

use nanocode_durability_core::{
    Base, BlockRef, Decision, DurableFold, EffectResult, Fact, FoldError, Input, InputKind, Intent,
    IntentTarget, Marker, ModelOut, PENDING_AFTER, Seen, TurnStatus,
};
use nanocode_tool_host::{ToolOutput, contract::ToolOutputWire};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, value::RawValue};

use crate::{
    client::{
        Prompt, PromptInput, UserInput,
        responses::{
            ContentItem, FunctionOutputBody, MessageRole, RenderTemplate, ResponseHistory,
            ResponseItem, ResponsesInput, Usage,
        },
        session::{TOOL_OUTPUT_TOKEN_LIMIT, folded_item, install_history_with_provenance},
        sim::{Mutation as ClientMutation, mutated as client_mutated},
    },
    sim::{Mutation, mutated},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexDecision {
    Template {
        request: Box<RawValue>,
        tool_output_tokens: usize,
    },
    Items(Vec<ResponseItem>),
    ClientItems(Vec<ResponseItem>),
    UserContent(Vec<ContentItem>),
    Rendered {
        call_id: String,
        items: Vec<ResponseItem>,
    },
    Compacted {
        item: ResponseItem,
        initial_context: Vec<ResponseItem>,
    },
    Splice {
        from: u32,
        to: u32,
        items: Vec<ResponseItem>,
    },
    Prefix(Vec<ResponseItem>),
    Render(Box<RenderTemplate>),
    LogicalTurn(u64),
    Context {
        workspace: String,
        item: ResponseItem,
    },
    Compacting(Box<Compacting>),
    Settings(Settings),
    Reasoning(crate::reasoning::ReasoningState),
    Continued(Option<(String, usize)>),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Settings {
    pub(crate) thinking: crate::Thinking,
    pub(crate) service_tier: crate::ServiceTier,
    pub(crate) reasoning_mode: crate::ReasoningMode,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    force_compaction: bool,
}

impl Settings {
    pub(crate) const fn new(
        thinking: crate::Thinking,
        service_tier: crate::ServiceTier,
        reasoning_mode: crate::ReasoningMode,
    ) -> Self {
        Self {
            thinking,
            service_tier,
            reasoning_mode,
            force_compaction: false,
        }
    }

    pub(crate) const fn with_force_compaction(mut self, force_compaction: bool) -> Self {
        self.force_compaction = force_compaction;
        self
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Compacting {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    template: Option<Template>,
    prefix: Vec<ResponseItem>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    client_authored: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context: Option<Context>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    render: Option<Rendered>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settings: Option<Settings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning: Option<crate::reasoning::ReasoningState>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    placed_steers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pre_turn: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct CodexFold {
    template: Option<Template>,
    prefix: Vec<ResponseItem>,
    history: Vec<ResponseItem>,
    client_authored: BTreeSet<String>,
    previous_response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    force_compaction: bool,
    queued: Vec<ResponseItem>,
    nested: BTreeSet<String>,
    abandoned: BTreeSet<String>,
    phase: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    render: Option<Rendered>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context: Option<Context>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    prompted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compacting: Option<Box<Compacting>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compaction_pre_turn: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unrooted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settings: Option<Settings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning: Option<crate::reasoning::ReasoningState>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    steers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    unplaced: BTreeMap<String, Unplaced>,
    #[serde(skip)]
    predecoded_results: HashMap<u64, (FunctionOutputBody, bool)>,
    #[serde(skip)]
    predecoded_responses: HashMap<u64, Response>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Unplaced {
    input: String,
    text: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<(String, u32)>,
}

pub(crate) enum SteerReceipt<'a> {
    Placed(&'a str),
    Unplaced(&'a str),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Context {
    workspace: String,
    item: ResponseItem,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Rendered {
    template: Box<RenderTemplate>,
    logical_turn: u64,
    sent: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Template {
    request: Map<String, Value>,
    tool_output_tokens: usize,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    #[default]
    Ready,
    Prompting {
        turn: String,
        prompt: Prompt,
    },
    Tools {
        model_out: u64,
        calls: Vec<Call>,
        #[serde(default)]
        round: Box<Round>,
    },
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Round {
    start: usize,
    id: String,
    output: Vec<ResponseItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sent: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    settled: Vec<Call>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Function,
    Custom,
    Rendered,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Call {
    id: String,
    kind: Kind,
    block: u32,
    intended: bool,
    output: bool,
    items: Option<Vec<ResponseItem>>,
    #[serde(default)]
    success: bool,
}

#[derive(Deserialize)]
struct BaseSnapshot {
    history: Vec<ResponseItem>,
    #[serde(default)]
    request_prefix: Option<Vec<ResponseItem>>,
    #[serde(default)]
    client_authored: BTreeSet<String>,
    #[serde(default)]
    force_compaction: bool,
}

#[derive(Deserialize)]
struct Replaced {
    output: Vec<ResponseItem>,
}

#[derive(Clone, Debug, Deserialize)]
struct Response {
    id: String,
    output: Vec<ResponseItem>,
    usage: Option<Usage>,
}

pub(crate) struct OpenCall {
    pub(crate) block: BlockRef,
    pub(crate) intended: bool,
    pub(crate) output: bool,
}

pub(crate) enum RoundStep {
    Settled {
        items: Vec<ResponseItem>,
        success: bool,
    },
    Intended,
    Undispatched,
}

pub(crate) struct OpenRound {
    pub(crate) history: Vec<ResponseItem>,
    pub(crate) id: String,
    pub(crate) output: Vec<ResponseItem>,
    pub(crate) continuation: Option<(String, usize)>,
    pub(crate) steps: Vec<(String, RoundStep)>,
}

fn rej<T>(seq: u64, reason: impl Into<String>) -> Result<T, FoldError> {
    Err(FoldError::Rejected {
        seq,
        reason: reason.into(),
    })
}

fn decode<T: serde::de::DeserializeOwned>(
    seq: u64,
    what: &str,
    json: &RawValue,
) -> Result<T, FoldError> {
    serde_json::from_str(json.get()).map_err(|e| FoldError::Decode {
        seq,
        reason: format!("Codex {what} does not decode: {e}"),
    })
}

fn fold_items<'a>(
    items: impl IntoIterator<Item = ResponseItem> + 'a,
    tokens: usize,
    name: &'a str,
) -> impl Iterator<Item = ResponseItem> + 'a {
    items
        .into_iter()
        .enumerate()
        .filter_map(move |(i, item)| folded_item(item, tokens, &format!("{name}:{i}")))
}

fn is_call_output(item: &ResponseItem, id: &str) -> bool {
    matches!(
        item,
        ResponseItem::FunctionCallOutput { call_id, .. }
        | ResponseItem::CustomToolCallOutput { call_id, .. }
        if call_id.as_ref() == id
    )
}

impl DurableFold for CodexFold {
    const FAMILY: &'static str = "codex";
    const FORMAT: u32 = 2;
    type Decision = CodexDecision;

    fn apply(&mut self, seq: u64, fact: Seen<'_, CodexDecision>) -> Result<(), FoldError> {
        if matches!(fact, Fact::Decision(Decision::Backend(_))) && self.pristine() {
            self.unrooted = true;
        }
        match fact {
            Fact::Base(base) => self.base(seq, &base),
            Fact::Input(input) => self.input(seq, &input),
            Fact::ModelOut(out) => self.model_out(seq, &out),
            Fact::Intent(intent) => self.intent(seq, &intent),
            Fact::EffectResult(result) => self.effect_result(seq, &result),
            Fact::Decision(decision) => self.decision(seq, decision),
            Fact::Marker(Marker::Status {
                turn,
                status: TurnStatus::Finished { .. },
            }) => {
                if self.open.as_ref() == Some(&turn) {
                    self.open = None;
                }
                Ok(())
            }
            Fact::Marker(_) => Ok(()),
        }
    }

    fn request(&self) -> Result<Vec<u8>, FoldError> {
        if let Some(r) = &self.render {
            let history = ResponseHistory::new(self.history.clone());
            let cont = self.previous_response_id.as_deref().zip(r.sent);
            return r
                .template
                .render(
                    ResponsesInput::history(&self.prefix, &history, None),
                    cont,
                    r.logical_turn,
                )
                .map(String::into_bytes)
                .map_err(|e| FoldError::Encode(e.to_string()));
        }
        let mut req = self
            .template
            .as_ref()
            .map_or_else(Map::new, |t| t.request.clone());
        let input: Vec<_> = self.prefix.iter().chain(&self.history).collect();
        req.insert(
            "input".into(),
            serde_json::to_value(input).map_err(|e| FoldError::Encode(e.to_string()))?,
        );
        serde_json::to_vec(&req).map_err(|e| FoldError::Encode(e.to_string()))
    }

    fn prepare_replay(&mut self, facts: &[(u64, nanocode_durability::facts::StoredFact)]) {
        #[cfg(not(target_family = "wasm"))]
        {
            use nanocode_durability::facts::Value as FactValue;
            let work: Vec<_> = facts
                .iter()
                .filter_map(|(seq, f)| match f {
                    Fact::EffectResult(r) => match &r.output {
                        FactValue::Inline(raw) => Some((*seq, true, raw.get())),
                        _ => None,
                    },
                    Fact::ModelOut(o) => match &o.response {
                        FactValue::Inline(raw) => Some((*seq, false, raw.get())),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            let workers = std::thread::available_parallelism()
                .map_or(1, std::num::NonZeroUsize::get)
                .min(8)
                .min(work.len());
            if work.len() < 16 || workers <= 1 {
                return;
            }
            self.finish_replay();
            std::thread::scope(|scope| {
                let handles: Vec<_> = work
                    .chunks(work.len().div_ceil(workers))
                    .map(|chunk| {
                        scope.spawn(move || {
                            let (mut res, mut resp) = (Vec::new(), Vec::new());
                            for &(seq, is_res, raw) in chunk {
                                if is_res {
                                    if let Ok(w) = serde_json::from_str::<ToolOutputWire>(raw)
                                        && let Ok(o) = ToolOutput::from_wire(w)
                                    {
                                        res.push((
                                            seq,
                                            (crate::model::function_output(o.output), o.success),
                                        ));
                                    }
                                } else if let Ok(r) = serde_json::from_str::<Response>(raw) {
                                    resp.push((seq, r));
                                }
                            }
                            (res, resp)
                        })
                    })
                    .collect();
                for h in handles {
                    let (res, resp) = h.join().expect("codex fold decoder worker panicked");
                    self.predecoded_results.extend(res);
                    self.predecoded_responses.extend(resp);
                }
            });
        }
        #[cfg(target_family = "wasm")]
        let _ = facts;
    }

    fn finish_replay(&mut self) {
        self.predecoded_results = HashMap::new();
        self.predecoded_responses = HashMap::new();
    }
}

impl CodexFold {
    pub(crate) fn logical_turn(&self) -> Option<(u64, Option<&str>)> {
        self.render
            .as_ref()
            .map(|r| (r.logical_turn, r.owner.as_deref()))
    }

    pub(crate) fn rendered_template(&self) -> Option<(&RenderTemplate, u64)> {
        self.render.as_ref().map(|r| (&*r.template, r.logical_turn))
    }

    pub(crate) fn prefix(&self) -> &[ResponseItem] {
        &self.prefix
    }

    pub(crate) fn history(&self) -> &[ResponseItem] {
        &self.history
    }

    pub(crate) const fn has_started(&self) -> bool {
        self.prompted || self.render.is_some() || self.open.is_some()
    }

    pub(crate) fn template(&self) -> Option<(&Map<String, Value>, usize)> {
        self.template
            .as_ref()
            .map(|t| (&t.request, t.tool_output_tokens))
    }

    pub(crate) fn previous_response_id(&self) -> Option<&str> {
        self.previous_response_id.as_deref()
    }

    pub(crate) fn context(&self) -> Option<(&str, &ResponseItem)> {
        self.context
            .as_ref()
            .map(|c| (c.workspace.as_str(), &c.item))
    }

    pub(crate) const fn client_authored(&self) -> &BTreeSet<String> {
        &self.client_authored
    }

    pub(crate) fn steer(&self, id: &str) -> Option<SteerReceipt<'_>> {
        self.steers
            .get(id)
            .map(|i| SteerReceipt::Placed(i))
            .or_else(|| {
                self.unplaced
                    .get(id)
                    .map(|u| SteerReceipt::Unplaced(&u.input))
            })
    }

    pub(crate) fn unprepared(&self) -> bool {
        !mutated(Mutation::FactsContextUnreinjected)
            && self.open_turn().is_some()
            && matches!(self.phase, Phase::Ready)
            && self.history.last().is_some_and(|i| {
                matches!(
                    i,
                    ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }
                ) || crate::client::session::is_summary_message(i)
            })
            && self.compaction_pre_turn.unwrap_or(true)
    }

    pub(crate) fn pending_steers(&self) -> Vec<(String, String, u32)> {
        let Some(open) = self.open_turn() else {
            return Vec::new();
        };
        self.unplaced
            .iter()
            .filter_map(|(id, u)| {
                let (turn, after) = u.pending.as_ref()?;
                (turn == open).then(|| (id.clone(), u.input.clone(), *after))
            })
            .collect()
    }

    pub(crate) fn open_turn(&self) -> Option<&str> {
        self.open
            .as_deref()
            .filter(|_| !matches!(self.phase, Phase::Prompting { .. }))
    }

    pub(crate) const fn ready(&self) -> bool {
        matches!(self.phase, Phase::Ready)
    }

    pub(crate) fn tool_output_tokens(&self) -> usize {
        self.template
            .as_ref()
            .map_or(TOOL_OUTPUT_TOKEN_LIMIT, |t| t.tool_output_tokens)
    }

    pub(crate) fn continued(&self) -> Option<(&str, usize)> {
        self.previous_response_id
            .as_deref()
            .zip(self.render.as_ref().and_then(|r| r.sent))
    }

    pub(crate) fn continuation(&self) -> Option<(String, usize)> {
        self.stored_continuation(
            self.previous_response_id.as_ref(),
            self.render.as_ref().and_then(|r| r.sent),
        )
    }

    pub(crate) const fn settings(&self) -> Option<Settings> {
        self.settings
    }

    pub(crate) const fn force_compaction(&self) -> bool {
        self.force_compaction
    }

    pub(crate) const fn context_tokens(&self) -> Option<u64> {
        self.context_tokens
    }

    pub(crate) const fn reasoning(&self) -> Option<&crate::reasoning::ReasoningState> {
        self.reasoning.as_ref()
    }

    pub(crate) fn resumable_history(&self) -> Vec<ResponseItem> {
        let mut history = self.history.clone();
        if let Phase::Tools { calls, .. } = &self.phase {
            let tokens = self.tool_output_tokens();
            for call in calls {
                let items = call.items.clone().unwrap_or_else(|| {
                    let unknown = nanocode_code_mode::contract::ToolOutputBody::Text(
                        crate::model::UNKNOWN_OUTCOME.into(),
                    );
                    vec![match call.kind {
                        Kind::Function => {
                            crate::model::function_tool_output(call.id.clone(), unknown)
                        }
                        Kind::Custom => crate::model::custom_tool_output(call.id.clone(), unknown),
                        Kind::Rendered => {
                            crate::model::tool_search_output(call.id.clone(), Vec::new())
                        }
                    }]
                });
                history.extend(fold_items(items, tokens, &call.id));
            }
            history.extend(self.queued.iter().cloned());
        }
        history
    }

    pub(crate) fn open_round(&self) -> Option<OpenRound> {
        let Phase::Tools { calls, round, .. } = &self.phase else {
            return None;
        };
        if round.id.is_empty() || !self.queued.is_empty() || round.start > self.history.len() {
            return None;
        }
        let steps = round
            .settled
            .iter()
            .chain(calls)
            .map(|c| {
                let step = match &c.items {
                    Some(items) => RoundStep::Settled {
                        items: items.clone(),
                        success: c.success,
                    },
                    None if c.intended || c.output => RoundStep::Intended,
                    None => RoundStep::Undispatched,
                };
                (c.id.clone(), step)
            })
            .collect();
        Some(OpenRound {
            history: self.history[..round.start].to_vec(),
            id: round.id.clone(),
            output: round.output.clone(),
            continuation: self.stored_continuation(round.previous_response_id.as_ref(), round.sent),
            steps,
        })
    }

    pub(crate) fn open_call(&self, id: &str) -> Option<OpenCall> {
        let Phase::Tools {
            model_out, calls, ..
        } = &self.phase
        else {
            return None;
        };
        calls.iter().find(|c| c.id == id).map(|c| OpenCall {
            block: BlockRef {
                model_out: *model_out,
                block: c.block,
            },
            intended: c.intended,
            output: c.output,
        })
    }

    pub(crate) fn settled_output(&self, id: &str) -> Option<&ResponseItem> {
        if let Phase::Tools { calls, .. } = &self.phase
            && let Some(c) = calls.iter().find(|c| c.id == id)
        {
            return c.items.iter().flatten().find(|i| is_call_output(i, id));
        }
        self.history.iter().rev().find(|i| is_call_output(i, id))
    }

    pub(crate) fn compaction(
        &self,
        logical_turn: u64,
        owner: &str,
        settings: Option<Settings>,
        pre_turn: bool,
    ) -> Compacting {
        Compacting {
            settings: settings.or(self.settings),
            reasoning: self.reasoning.clone(),
            template: self.template.clone(),
            prefix: self.prefix.clone(),
            client_authored: self.client_authored.clone(),
            context: self.context.clone(),
            render: self.render.as_ref().map(|r| Rendered {
                template: r.template.clone(),
                logical_turn: if mutated(Mutation::CompactionTurnUncounted) {
                    r.logical_turn
                } else {
                    logical_turn
                },
                sent: None,
                owner: Some(owner.to_owned()),
            }),
            placed_steers: self.steers.keys().cloned().collect(),
            pre_turn: Some(pre_turn),
        }
    }

    fn stored_continuation(
        &self,
        id: Option<&String>,
        sent: Option<usize>,
    ) -> Option<(String, usize)> {
        self.render.as_ref().filter(|r| {
            r.template.stores() || client_mutated(ClientMutation::StoreFalseKeepsContinuation)
        })?;
        Some((id.cloned()?, sent?.checked_sub(self.prefix.len())?))
    }

    fn reset_after_compaction(&mut self) {
        self.context_tokens = None;
        self.force_compaction = false;
        self.previous_response_id = None;
    }

    fn render_mut(&mut self, seq: u64, reason: &str) -> Result<&mut Rendered, FoldError> {
        self.render.as_mut().ok_or_else(|| FoldError::Rejected {
            seq,
            reason: reason.into(),
        })
    }

    fn place(&mut self, items: &[ResponseItem]) {
        if self.unplaced.is_empty() {
            return;
        }
        let messages: Vec<Vec<&str>> = items
            .iter()
            .filter_map(|item| match item {
                ResponseItem::Message {
                    role: MessageRole::User,
                    content,
                    ..
                } => Some(
                    content
                        .iter()
                        .filter_map(|p| match p {
                            ContentItem::InputText { text } => Some(&**text),
                            _ => None,
                        })
                        .collect(),
                ),
                _ => None,
            })
            .collect();
        let placed: Vec<_> = self
            .unplaced
            .iter()
            .filter(|(_, u)| {
                messages
                    .iter()
                    .any(|t| t.iter().copied().eq(u.text.iter().map(String::as_str)))
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in placed {
            if let Some(u) = self.unplaced.remove(&id) {
                self.steers.insert(id, u.input);
            }
        }
    }

    fn record(&mut self, items: impl IntoIterator<Item = ResponseItem>, name: &str) {
        let recorded: Vec<_> = fold_items(items, self.tool_output_tokens(), name).collect();
        if !recorded.is_empty() {
            self.compaction_pre_turn = None;
        }
        match self.phase {
            Phase::Ready => self.history.extend(recorded),
            Phase::Prompting { .. } | Phase::Tools { .. } => self.queued.extend(recorded),
        }
    }

    fn base(&mut self, seq: u64, base: &Base<&RawValue>) -> Result<(), FoldError> {
        if !self.history.is_empty() || self.template.is_some() {
            return rej(seq, "a Codex base seeds only an empty fold");
        }
        let s: BaseSnapshot = decode(seq, "checkpoint", base.checkpoint)?;
        self.history = s.history;
        self.prefix = s.request_prefix.unwrap_or_default();
        self.client_authored = s.client_authored;
        self.force_compaction = s.force_compaction;
        Ok(())
    }

    fn input(&mut self, seq: u64, input: &Input<&RawValue>) -> Result<(), FoldError> {
        if let InputKind::Steer {
            message_id: Some(id),
        } = &input.kind
        {
            let prompt: Prompt = decode(seq, "steer", input.value)?;
            let meta: Value = decode(seq, "steer metadata", input.metadata)?;
            let pending = meta[PENDING_AFTER]
                .as_u64()
                .map(u32::try_from)
                .transpose()
                .map_err(|e| FoldError::Rejected {
                    seq,
                    reason: format!("a pending steer's call: {e}"),
                })?
                .map(|after| (input.turn.clone(), after));
            if !self.steers.contains_key(id) && !self.unplaced.contains_key(id) {
                self.unplaced.insert(
                    id.clone(),
                    Unplaced {
                        input: input.value.get().to_owned(),
                        text: instruction_text(&prompt.instruction),
                        pending,
                    },
                );
            }
            return Ok(());
        }
        let is_prompt = matches!(input.kind, InputKind::Prompt);
        if is_prompt {
            self.prompted = true;
        }
        if self.prompted == is_prompt
            && !(input.turn.is_empty() && matches!(input.kind, InputKind::Harness))
        {
            self.open = Some(input.turn.clone());
        }
        if matches!(input.kind, InputKind::Harness) {
            let decision: CodexDecision = decode(seq, "harness decision", input.value)?;
            self.backend(seq, &decision)?;
            if let (CodexDecision::LogicalTurn(_), Some(r)) = (&decision, &mut self.render) {
                r.owner = Some(input.turn.clone());
            }
            return Ok(());
        }
        let prompt: Prompt = decode(seq, "prompt", input.value)?;
        match text_content(&prompt.instruction) {
            Some(content) => {
                self.record(crate::model::prompt_messages(&prompt, content), &input.turn);
                Ok(())
            }
            None if matches!(self.phase, Phase::Ready) => {
                self.phase = Phase::Prompting {
                    turn: input.turn.clone(),
                    prompt,
                };
                Ok(())
            }
            None => rej(seq, "a Codex prompt with media arrived inside a round"),
        }
    }

    fn model_out(&mut self, seq: u64, out: &ModelOut<&RawValue>) -> Result<(), FoldError> {
        if let Some(compacting) = self.compacting.take() {
            return self.install(seq, *compacting, out);
        }
        if out.content.is_some() {
            return rej(
                seq,
                "a Codex response names its content by reference, which it never writes",
            );
        }
        if !matches!(self.phase, Phase::Ready) {
            return rej(seq, "a Codex response arrived before its round settled");
        }
        let resp = match self.predecoded_responses.remove(&seq) {
            Some(r) => r,
            None => decode(seq, "response", out.response)?,
        };
        if !self.prompted {
            self.open = Some(out.turn.clone());
        }
        let calls: Vec<_> = resp
            .output
            .iter()
            .enumerate()
            .filter_map(|(b, i)| call(b, i))
            .collect();
        let round = (!calls.is_empty()).then(|| Round {
            start: self.history.len(),
            id: resp.id.clone(),
            output: resp.output.clone(),
            previous_response_id: self.previous_response_id.clone(),
            sent: self.render.as_ref().and_then(|r| r.sent),
            settled: Vec::new(),
        });
        self.context_tokens = resp.usage.map(|u| u.total_tokens);
        self.previous_response_id = Some(resp.id);
        self.record(resp.output, &seq.to_string());
        let held = self.prefix.len() + self.history.len();
        if let Some(r) = &mut self.render {
            r.sent = Some(held);
        }
        if let Some(round) = round {
            self.phase = Phase::Tools {
                model_out: seq,
                calls,
                round: Box::new(round),
            };
        }
        Ok(())
    }

    fn intent(&mut self, seq: u64, intent: &Intent<&RawValue>) -> Result<(), FoldError> {
        let block = match &intent.target {
            IntentTarget::Nested { .. } => {
                return if self.nested.insert(intent.call_id.clone()) {
                    Ok(())
                } else {
                    rej(seq, "a nested Codex call is intended twice")
                };
            }
            IntentTarget::ToolUse(block) => *block,
        };
        let (model_out, call) = self.call(seq, &intent.call_id)?;
        if block
            != (BlockRef {
                model_out,
                block: call.block,
            })
        {
            return rej(
                seq,
                "a Codex intent names another output item than its call",
            );
        }
        if call.intended {
            return rej(seq, "a Codex call is intended twice");
        }
        call.intended = true;
        Ok(())
    }

    fn call(&mut self, seq: u64, id: &str) -> Result<(u64, &mut Call), FoldError> {
        let Phase::Tools {
            model_out, calls, ..
        } = &mut self.phase
        else {
            return rej(seq, "a Codex tool call arrived outside a tool round");
        };
        let model_out = *model_out;
        calls
            .iter_mut()
            .find(|c| c.id == id)
            .map(|c| (model_out, c))
            .ok_or_else(|| FoldError::Rejected {
                seq,
                reason: "a Codex tool call names no call of its round".into(),
            })
    }

    fn effect_result(
        &mut self,
        seq: u64,
        result: &EffectResult<&RawValue>,
    ) -> Result<(), FoldError> {
        if self.nested.remove(&result.call_id) || self.abandoned.remove(&result.call_id) {
            return Ok(());
        }
        let (body, success) = match self.predecoded_results.remove(&seq) {
            Some(decoded) => decoded,
            None => {
                let wire: ToolOutputWire = decode(seq, "tool output", result.output)?;
                let out = ToolOutput::from_wire(wire).map_err(|e| FoldError::Rejected {
                    seq,
                    reason: e.to_string(),
                })?;
                (crate::model::function_output(out.output), out.success)
            }
        };
        let renders = self.render.is_some();
        let (_, call) = self.call(seq, &result.call_id)?;
        if !call.intended && !renders {
            return rej(seq, "a Codex tool result has no intent before it");
        }
        if call.output {
            return rej(seq, "a Codex tool result arrived twice");
        }
        call.output = true;
        call.success = success;
        call.items = match call.kind {
            Kind::Function => Some(vec![ResponseItem::function_call_output(
                call.id.clone(),
                body,
            )]),
            Kind::Custom => Some(vec![ResponseItem::custom_tool_output(
                call.id.clone(),
                None,
                body,
            )]),
            Kind::Rendered => None,
        };
        self.settle();
        Ok(())
    }

    fn settle(&mut self) {
        let Phase::Tools { calls, round, .. } = &mut self.phase else {
            return;
        };
        let done = calls.iter().take_while(|c| c.items.is_some()).count();
        let settled: Vec<_> = calls.drain(..done).collect();
        let finished = calls.is_empty();
        if finished {
            self.phase = Phase::Ready;
        } else {
            round.settled.extend(settled.iter().cloned());
        }
        let tokens = self.tool_output_tokens();
        for call in settled {
            let items = call.items.expect("a settled Codex call has its output");
            self.history.extend(fold_items(items, tokens, &call.id));
        }
        if finished {
            self.history.append(&mut self.queued);
        }
    }

    fn decision(&mut self, seq: u64, decision: Decision<&CodexDecision>) -> Result<(), FoldError> {
        match decision {
            Decision::Time { .. } | Decision::Id { .. } | Decision::Host { .. } => Ok(()),
            Decision::Route { .. } if self.unrooted && self.template.is_none() => Ok(()),
            Decision::Route { model } => {
                let Some(t) = &mut self.template else {
                    return rej(seq, "a Codex route switch arrived before its template");
                };
                t.request.insert("model".into(), Value::String(model));
                Ok(())
            }
            Decision::Backend(decision) => self.backend(seq, decision),
        }
    }

    fn backend(&mut self, seq: u64, decision: &CodexDecision) -> Result<(), FoldError> {
        match decision {
            CodexDecision::Template {
                request,
                tool_output_tokens,
            } => {
                let request: Map<String, Value> = decode(seq, "request template", request)?;
                if request.contains_key("input") {
                    return rej(seq, "a Codex template carries input");
                }
                self.template = Some(Template {
                    request,
                    tool_output_tokens: *tool_output_tokens,
                });
            }
            CodexDecision::Items(items) => {
                self.place(items);
                self.record(items.iter().cloned(), &seq.to_string());
            }
            CodexDecision::ClientItems(items) => {
                for item in items {
                    let Some(id) = item.id().filter(|id| !id.is_empty()) else {
                        return rej(seq, "a client-authored Codex item carries no id");
                    };
                    if matches!(
                        item,
                        ResponseItem::Message {
                            role: MessageRole::Developer,
                            ..
                        }
                    ) {
                        self.client_authored.insert(id.to_string());
                    }
                }
                self.record(items.iter().cloned(), &seq.to_string());
            }
            CodexDecision::UserContent(content) => {
                let Phase::Prompting { turn, prompt } = std::mem::take(&mut self.phase) else {
                    return rej(
                        seq,
                        "Codex user content arrived without a prompt awaiting it",
                    );
                };
                self.record(
                    crate::model::prompt_messages(&prompt, content.to_vec()),
                    &turn,
                );
                self.history.append(&mut self.queued);
            }
            CodexDecision::Rendered { call_id, items } => {
                return self.rendered(seq, call_id, items);
            }
            CodexDecision::Compacted {
                item,
                initial_context,
            } => {
                if !matches!(self.phase, Phase::Ready) {
                    return rej(seq, "a Codex compaction arrived inside a round");
                }
                self.history = install_history_with_provenance(
                    &self.history,
                    initial_context,
                    item.clone(),
                    &self.client_authored,
                );
                self.reset_after_compaction();
                self.discontinue();
            }
            CodexDecision::Splice { from, to, items } => {
                self.place(items);
                return self.splice(seq, *from, *to, items);
            }
            CodexDecision::Prefix(items) => {
                self.prefix.clone_from(items);
                self.discontinue();
            }
            CodexDecision::Render(template) => match &mut self.render {
                Some(r) => r.template.clone_from(template),
                None => {
                    self.render = Some(Rendered {
                        template: template.clone(),
                        logical_turn: 0,
                        sent: None,
                        owner: None,
                    });
                }
            },
            CodexDecision::LogicalTurn(_) if self.unrooted && self.render.is_none() => {}
            CodexDecision::LogicalTurn(turn) => {
                self.render_mut(
                    seq,
                    "a Codex logical turn arrived before its render template",
                )?
                .logical_turn = *turn;
            }
            CodexDecision::Context { workspace, item } => {
                self.context = Some(Context {
                    workspace: workspace.clone(),
                    item: item.clone(),
                });
            }
            CodexDecision::Settings(settings) => {
                self.force_compaction |= settings.force_compaction;
                self.settings = Some(settings.with_force_compaction(false));
            }
            CodexDecision::Continued(continued) => {
                self.render_mut(
                    seq,
                    "a Codex continuation arrived before its render template",
                )?
                .sent = continued.as_ref().map(|(_, s)| *s);
                self.previous_response_id = continued.as_ref().map(|(id, _)| id.clone());
            }
            CodexDecision::Reasoning(reasoning) => self.reasoning = Some(reasoning.clone()),
            CodexDecision::Compacting(compacting) => {
                if self.compacting.is_some() {
                    return rej(seq, "a Codex compaction opened twice");
                }
                self.compacting = Some(compacting.clone());
            }
        }
        Ok(())
    }

    fn pristine(&self) -> bool {
        !self.unrooted
            && !self.prompted
            && self.template.is_none()
            && self.render.is_none()
            && self.history.is_empty()
            && self.prefix.is_empty()
            && self.open.is_none()
            && matches!(self.phase, Phase::Ready)
    }

    fn install(
        &mut self,
        seq: u64,
        c: Compacting,
        out: &ModelOut<&RawValue>,
    ) -> Result<(), FoldError> {
        if matches!(self.phase, Phase::Tools { .. }) {
            return rej(seq, "a Codex compaction arrived inside a round");
        }
        let resp: Replaced = decode(seq, "compacted history", out.response)?;
        if c.pre_turn != Some(true) {
            self.phase = Phase::Ready;
            self.prompted = false;
        }
        self.compaction_pre_turn = c.pre_turn;
        self.settings = c.settings;
        self.reasoning = c.reasoning;
        self.template = c.template;
        self.prefix = c.prefix;
        self.client_authored = c.client_authored;
        self.context = c.context;
        self.render = c.render;
        for id in c.placed_steers {
            if let Some(u) = self.unplaced.remove(&id) {
                self.steers.insert(id, u.input);
            }
        }
        self.place(&resp.output);
        self.history = resp.output;
        self.reset_after_compaction();
        self.queued.clear();
        self.unrooted = false;
        Ok(())
    }

    fn discontinue(&mut self) {
        if let Some(r) = &mut self.render {
            r.sent = None;
        }
    }

    fn splice(
        &mut self,
        seq: u64,
        from: u32,
        to: u32,
        items: &[ResponseItem],
    ) -> Result<(), FoldError> {
        let (from, to) = (
            usize::try_from(from).expect("u32 fits usize"),
            usize::try_from(to).expect("u32 fits usize"),
        );
        if self.unrooted && to > self.history.len() {
            return Ok(());
        }
        if from > to || to > self.history.len() {
            return rej(seq, "a Codex splice falls outside the history");
        }
        if let Phase::Tools { calls, .. } = std::mem::take(&mut self.phase) {
            self.abandoned.extend(
                calls
                    .into_iter()
                    .filter(|c| c.intended && !c.output)
                    .map(|c| c.id),
            );
        }
        self.queued.clear();
        self.compaction_pre_turn = None;
        self.history.splice(from..to, items.iter().cloned());
        let touches = self
            .render
            .as_ref()
            .and_then(|r| r.sent)
            .is_some_and(|s| self.prefix.len().saturating_add(from) < s);
        if mutated(Mutation::TailSpliceDiscontinues) || touches {
            self.discontinue();
        }
        Ok(())
    }

    fn rendered(
        &mut self,
        seq: u64,
        call_id: &str,
        items: &[ResponseItem],
    ) -> Result<(), FoldError> {
        if let Ok((_, call)) = self.call(seq, call_id) {
            if !call.output {
                return rej(
                    seq,
                    "a rendered Codex tool output arrived before its result",
                );
            }
            if (call.kind == Kind::Rendered && call.items.is_none())
                || (call.kind != Kind::Rendered && items.len() > 1)
            {
                call.items = Some(items.to_vec());
                self.settle();
                return Ok(());
            }
            return rej(seq, "a rendered Codex tool output has no unrendered call");
        }
        if items.len() > 1
            && let Some(pos) = self
                .history
                .iter()
                .rposition(|i| is_call_output(i, call_id))
        {
            let replacement: Vec<_> =
                fold_items(items.iter().cloned(), self.tool_output_tokens(), call_id).collect();
            self.history.splice(pos..=pos, replacement);
            if let Phase::Tools { round, .. } = &mut self.phase
                && let Some(s) = round.settled.iter_mut().find(|c| c.id == call_id)
            {
                s.items = Some(items.to_vec());
            }
            return Ok(());
        }
        rej(seq, "a rendered Codex tool output has no unrendered call")
    }
}

fn call(block: usize, item: &ResponseItem) -> Option<Call> {
    let (id, kind) = match item {
        ResponseItem::FunctionCall { call_id, .. } => (call_id.to_string(), Kind::Function),
        ResponseItem::CustomToolCall { call_id, .. } => (call_id.to_string(), Kind::Custom),
        ResponseItem::ToolSearchCall {
            call_id: Some(call_id),
            execution,
            ..
        } if &**execution == "client" => (call_id.to_string(), Kind::Rendered),
        _ => return None,
    };
    Some(Call {
        id,
        kind,
        block: u32::try_from(block).expect("a Codex response holds fewer items than u32 counts"),
        intended: false,
        output: false,
        items: None,
        success: false,
    })
}

pub(crate) fn instruction_text(instruction: &PromptInput) -> Vec<String> {
    match instruction {
        PromptInput::Text(text) => vec![text.as_str().to_owned()],
        PromptInput::Content(items) => items
            .iter()
            .filter_map(|i| match i {
                UserInput::Text { text } => Some(text.as_str().to_owned()),
                _ => None,
            })
            .collect(),
    }
}

pub(crate) fn text_content(instruction: &PromptInput) -> Option<Vec<ContentItem>> {
    match instruction {
        PromptInput::Text(text) => Some(vec![ContentItem::input_text(text.as_str())]),
        PromptInput::Content(items) => items
            .iter()
            .map(|i| match i {
                UserInput::Text { text } => Some(ContentItem::input_text(text.as_str())),
                _ => None,
            })
            .collect(),
    }
}

#[doc(hidden)]
pub fn check_rendered_and_notify_fold(seed: u64) -> Result<(usize, usize), String> {
    struct Runner {
        fold: CodexFold,
        seq: u64,
    }
    impl Runner {
        fn next(&mut self) -> u64 {
            let s = self.seq;
            self.seq += 1;
            s
        }
        fn out(&mut self, turn: &str, id: String, output: Value) -> Result<(), String> {
            let resp =
                serde_json::value::to_raw_value(&serde_json::json!({"id": id, "output": output}))
                    .map_err(|e| e.to_string())?;
            let seq = self.next();
            self.fold
                .model_out(
                    seq,
                    &ModelOut {
                        turn: turn.into(),
                        response: resp.as_ref(),
                        content: None,
                        duration_ns: None,
                        attempt: None,
                        time_to_first_event_ns: None,
                        time_to_first_output_ns: None,
                        replayed: false,
                    },
                )
                .map_err(|e| e.to_string())
        }
        fn intent(&mut self, id: &str) -> Result<(), String> {
            let seq = self.next();
            self.fold
                .call(seq, id)
                .map_err(|e| e.to_string())?
                .1
                .intended = true;
            Ok(())
        }
        fn res(&mut self, id: &str, text: &str) -> Result<(), String> {
            let out = serde_json::value::to_raw_value(
                &serde_json::json!({"success": true, "output": text}),
            )
            .map_err(|e| e.to_string())?;
            let seq = self.next();
            self.fold
                .effect_result(
                    seq,
                    &EffectResult {
                        call_id: id.into(),
                        output: out.as_ref(),
                        duration_ns: None,
                        status: None,
                        tool: None,
                        structured_result: None,
                    },
                )
                .map_err(|e| e.to_string())
        }
        fn rend(&mut self, id: &str, items: &[ResponseItem]) -> Result<(), String> {
            let seq = self.next();
            self.fold
                .rendered(seq, id, items)
                .map_err(|e| e.to_string())
        }
    }
    let dev =
        |text: &str| ResponseItem::message(MessageRole::Developer, [ContentItem::input_text(text)]);
    let custom_out = |id: &str, text: &str| {
        ResponseItem::custom_tool_output(id.to_owned(), None, FunctionOutputBody::Text(text.into()))
    };
    let custom_call = |id: &str, input: &str| serde_json::json!({"type": "custom_tool_call", "call_id": id, "name": "exec", "input": input});
    let mut r = Runner {
        fold: CodexFold::default(),
        seq: 1,
    };
    let ts_id = format!("ts_{seed}");
    r.out(
        "t1",
        format!("resp_ts_{seed}"),
        serde_json::json!([{"type": "tool_search_call", "call_id": ts_id, "execution": "client", "arguments": {"query": "git"}}]),
    )?;
    r.intent(&ts_id)?;
    r.res(&ts_id, "ok")?;
    let ts_out: ResponseItem = serde_json::from_value(
        serde_json::json!({"type": "tool_search_output", "call_id": ts_id, "status": "completed", "execution": "client", "tools": []}),
    )
    .map_err(|e| e.to_string())?;
    r.rend(&ts_id, &[ts_out])?;
    if !matches!(r.fold.phase, Phase::Ready) {
        return Err("ToolSearchCall did not settle to Phase::Ready after Rendered".to_owned());
    }
    let ts_count = r
        .fold
        .history
        .iter()
        .filter(|i| matches!(i, ResponseItem::ToolSearchOutput { .. }))
        .count();
    let c1 = format!("exec_single_{seed}");
    r.out(
        "t2",
        format!("resp_c1_{seed}"),
        Value::Array(vec![custom_call(&c1, "notify('n1'); text('done');")]),
    )?;
    r.intent(&c1)?;
    r.res(&c1, "done")?;
    r.rend(
        &c1,
        &[
            custom_out(&c1, "done"),
            dev("notify-single-1"),
            dev("notify-single-2"),
        ],
    )?;
    let (ca, cb) = (format!("exec_a_{seed}"), format!("exec_b_{seed}"));
    r.out(
        "t3",
        format!("resp_par_{seed}"),
        Value::Array(vec![
            custom_call(&ca, "text('a')"),
            custom_call(&cb, "notify('nb'); text('b')"),
        ]),
    )?;
    r.intent(&ca)?;
    r.intent(&cb)?;
    r.res(&cb, "b")?;
    r.rend(&cb, &[custom_out(&cb, "b"), dev("notify-par-b")])?;
    r.res(&ca, "a")?;
    if !matches!(r.fold.phase, Phase::Ready) {
        return Err("parallel notify calls did not settle to Phase::Ready".to_owned());
    }
    let json = serde_json::to_string(&r.fold.history).map_err(|e| e.to_string())?;
    for marker in ["notify-single-1", "notify-single-2", "notify-par-b"] {
        if !json.contains(marker) {
            return Err(format!("missing notify marker {marker} in folded history"));
        }
    }
    let pos_a = json
        .find(&format!("\"call_id\":\"{ca}\""))
        .ok_or("missing ca in history")?;
    let pos_nb = json
        .find("notify-par-b")
        .ok_or("missing notify-par-b in history")?;
    if pos_nb < pos_a {
        return Err("parallel notify-par-b reordered before exec_a".to_owned());
    }
    let notify_count = r
        .fold
        .history
        .iter()
        .filter(|i| matches!(i, ResponseItem::Message { .. }))
        .count();
    Ok((ts_count, notify_count))
}
