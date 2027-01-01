use std::{borrow::Cow, collections::HashSet};

use nanocode_agent_core::{
    HarnessFamily, ServiceTier, SessionCheckpoint, Thinking,
    input::Prompt,
    session::{ToolOutcome, TranscriptItem},
};
use nanocode_code_mode::contract::{ToolOutputBody, ToolOutputWire};
use nanocode_durability::{
    AdmittedTurn, Advanced, Checkpoint, CheckpointFormat, EncodedPayload, Error, FormatFuture,
    Hydrated, PayloadReader, Previous, RenderCheckpoint, Result, SeedFact, SessionRecord,
    UnfinishedFacts, UnfinishedSteer, UnfinishedTurn,
    facts::{
        BlockRef, DurableFold as _, EffectResult, Fact, Input, InputKind, Intent, IntentTarget,
        ModelOut, PENDING_AFTER,
    },
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, value::RawValue};

use crate::{
    CodexCheckpointExt as _,
    client::{
        ContentItem, FunctionOutputBody, MessageRole, ResponseItem, ResponseItemId,
        responses::ReasoningSummary,
    },
    durability::{CodexDecision, CodexFold, context, fold},
    session::SessionSnapshot,
};

pub struct CodexCheckpointFormat;

type FmtFut<'a, T> = FormatFuture<'a, Result<T>>;

fn raw_val<T: serde::Serialize + ?Sized>(v: &T) -> Result<Box<RawValue>> {
    serde_json::value::to_raw_value(v).map_err(Error::InvalidPayload)
}

fn from_json<T: DeserializeOwned>(v: Value) -> Result<T> {
    serde_json::from_value(v).map_err(Error::InvalidPayload)
}

fn to_json<T: serde::Serialize>(v: T) -> Result<Value> {
    serde_json::to_value(v).map_err(Error::InvalidPayload)
}

fn seed(turn: &str, decision: CodexDecision) -> Result<SeedFact> {
    let fact = crate::model::run::facts::decided_by(true, turn, decision)
        .map_err(|e| Error::InvalidState(format!("a Codex seed fact: {e}")))?;
    fact.try_map(|v| Ok(v.clone()), raw_val)
}

fn wire_raw(
    output: ToolOutputBody,
    success: bool,
    metadata: Option<Box<RawValue>>,
) -> Result<Box<RawValue>> {
    raw_val(&ToolOutputWire {
        output,
        success,
        structured_result: None,
        metadata,
        process_trace: None,
    })
}

async fn load_typed(
    r: PayloadReader<'_>,
    stored: Value,
    read: &mut HashSet<String>,
) -> Result<(Checkpoint, Hydrated)> {
    let (h, keys) = context::load_hydrated_with_keys(r, from_json(stored)?).await?;
    read.extend(keys);
    typed(h)
}

impl CheckpointFormat for CodexCheckpointFormat {
    fn family(&self) -> HarnessFamily {
        HarnessFamily::Codex
    }

    fn owns(&self, cp: &Value) -> bool {
        cp.get("provider").is_none() && cp.get("format").is_none()
    }

    fn hydrate<'a>(&'a self, r: PayloadReader<'a>, stored: Value) -> FmtFut<'a, Value> {
        Box::pin(async move { hydrate(r, stored, &mut HashSet::new()).await })
    }

    fn hydrate_noting<'a>(
        &'a self,
        r: PayloadReader<'a>,
        stored: Value,
        read: &'a mut HashSet<String>,
    ) -> FmtFut<'a, Value> {
        Box::pin(hydrate(r, stored, read))
    }

    fn hydrate_typed<'a>(
        &'a self,
        r: PayloadReader<'a>,
        stored: Value,
        read: &'a mut HashSet<String>,
    ) -> FmtFut<'a, (Checkpoint, Option<Hydrated>)> {
        Box::pin(async move {
            let (cp, h) = load_typed(r, stored, read).await?;
            Ok((cp, Some(h)))
        })
    }

    fn advance_typed<'a>(
        &'a self,
        r: PayloadReader<'a>,
        stored: Value,
        read: &'a mut HashSet<String>,
        prev: Previous,
    ) -> FmtFut<'a, Advanced> {
        Box::pin(advance(r, stored, read, prev))
    }

    fn hydrate_continuation<'a>(
        &'a self,
        r: PayloadReader<'a>,
        cont: Value,
    ) -> FmtFut<'a, Option<Value>> {
        Box::pin(async move {
            Ok(Some(
                serde_json::json!({ "history": context::continuation_history(r, cont).await? }),
            ))
        })
    }

    fn encode(&self, cp: Value) -> Result<EncodedPayload> {
        Ok(context::prepare_snapshot(from_json(cp)?, &HashSet::new())?.payload)
    }

    fn session_checkpoint(&self, rec: &SessionRecord, cp: Value) -> Result<SessionCheckpoint> {
        SessionCheckpoint::codex(
            rec.session_id.clone(),
            rec.lineage.clone(),
            rec.model.default_thinking(),
            from_json(cp)?,
        )
        .map_err(|e| Error::InvalidState(e.to_string()))
    }

    fn thinking(&self, rec: &SessionRecord, cp: &Value) -> Result<Thinking> {
        match cp.get("thinking").filter(|v| !v.is_null()) {
            Some(t) => Thinking::deserialize(t).map_err(Error::InvalidPayload),
            None => Ok(rec.model.default_thinking()),
        }
    }

    fn service_tier(&self, cp: &Value) -> Result<Option<ServiceTier>> {
        match cp.get("service_tier").filter(|v| !v.is_null()) {
            Some(t) => ServiceTier::deserialize(t)
                .map(Some)
                .map_err(Error::InvalidPayload),
            None => Ok(Some(ServiceTier::Standard)),
        }
    }

    fn seed_facts(
        &self,
        turn: &str,
        cp: &Value,
        prompted: &[SeedFact],
    ) -> Result<Option<Vec<SeedFact>>> {
        let snapshot: SessionSnapshot = from_json(cp.clone())?;
        let mut fold = CodexFold::default();
        for (seq, fact) in (1..).zip(prompted) {
            let fact = fact.try_map(
                |v| Ok(v.clone()),
                |d| serde_json::from_str(d.get()).map_err(Error::InvalidPayload),
            )?;
            fold.apply(seq, fact.seen())
                .map_err(|e| Error::InvalidState(format!("a Codex session's carried turn: {e}")))?;
        }
        let prompts = u32::try_from(fold.history().len())
            .map_err(|e| Error::InvalidState(format!("a Codex history index: {e}")))?;
        let cleared = (prompts > 0).then_some(CodexDecision::Splice {
            from: 0,
            to: prompts,
            items: Vec::new(),
        });
        cleared
            .into_iter()
            .chain(snapshot.seeded())
            .map(|d| seed(turn, d))
            .collect::<Result<Vec<_>>>()
            .map(Some)
    }

    fn unfinished_facts<'a>(
        &'a self,
        r: PayloadReader<'a>,
        cp: Option<&'a Value>,
        unfinished: &'a UnfinishedTurn,
    ) -> FmtFut<'a, Option<UnfinishedFacts>> {
        Box::pin(async move {
            let held = cp
                .and_then(|c| c["history"].as_array())
                .map_or(&[][..], Vec::as_slice);
            let mut turn = Vec::new();
            if unfinished.continuation.is_none()
                && held.last().is_some_and(|i| i["type"] == "compaction")
            {
                let from = u32::try_from(held.len())
                    .map_err(|e| Error::InvalidState(format!("a Codex unfinished turn: {e}")))?;
                turn.push(seed(
                    &unfinished.turn,
                    CodexDecision::Splice {
                        from,
                        to: from + 1,
                        items: Vec::new(),
                    },
                )?);
            }
            turn.extend(unfinished_facts(r, held, unfinished).await?);
            Ok(Some(UnfinishedFacts {
                settled: Vec::new(),
                turn,
            }))
        })
    }

    fn transcript(&self, cp: &Value, _turns: &[AdmittedTurn<'_>]) -> Vec<TranscriptItem> {
        let mut items = Vec::new();
        for item in cp["history"].as_array().into_iter().flatten() {
            transcript_item(item, &mut items);
        }
        items
    }

    fn thinking_typed(
        &self,
        rec: &SessionRecord,
        head: &Value,
        _: &Hydrated,
    ) -> Option<Result<Thinking>> {
        Some(self.thinking(rec, head))
    }

    fn service_tier_typed(
        &self,
        head: &Value,
        _: &Hydrated,
    ) -> Option<Result<Option<ServiceTier>>> {
        Some(self.service_tier(head))
    }

    fn transcript_typed(
        &self,
        hydrated: &Hydrated,
        _: &[AdmittedTurn<'_>],
    ) -> Option<Vec<TranscriptItem>> {
        let history = hydrated
            .get::<context::HydratedSnapshot>()?
            .snapshot
            .history_from(0);
        let mut items = Vec::with_capacity(history.size_hint().0);
        for item in history {
            transcript_response_item(item, &mut items);
        }
        Some(items)
    }
}

fn push_tool(items: &mut Vec<TranscriptItem>, call_id: &str, name: &str, arguments: &str) {
    items.push(TranscriptItem::Tool {
        call_id: call_id.into(),
        name: name.into(),
        arguments: arguments.into(),
        parent_call_id: None,
    });
}

fn push_tool_result(items: &mut Vec<TranscriptItem>, call_id: &str, output: &str) {
    let outcome = if output.contains("outcome unknown") {
        ToolOutcome::Unknown
    } else {
        ToolOutcome::Completed
    };
    items.push(TranscriptItem::tool_result(call_id, output, outcome));
}

fn transcript_response_item(item: &ResponseItem, items: &mut Vec<TranscriptItem>) {
    match item {
        ResponseItem::Message { role, content, .. } => {
            for part in content {
                match (role, part) {
                    (MessageRole::User, ContentItem::InputText { text })
                        if !text.is_empty() && !is_injected_context(text) =>
                    {
                        items.push(TranscriptItem::User(text.as_ref().into()));
                    }
                    (
                        MessageRole::Assistant,
                        ContentItem::OutputText { text, .. } | ContentItem::InputText { text },
                    ) if !text.is_empty() => {
                        items.push(TranscriptItem::Assistant(text.as_ref().into()));
                    }
                    _ => {}
                }
            }
        }
        ResponseItem::Reasoning { summary, .. } => {
            for ReasoningSummary::SummaryText { text } in summary {
                if !text.is_empty() {
                    items.push(TranscriptItem::Reasoning(text.as_ref().into()));
                }
            }
        }
        ResponseItem::FunctionCall {
            call_id,
            name,
            arguments: arg,
            ..
        }
        | ResponseItem::CustomToolCall {
            call_id,
            name,
            input: arg,
            ..
        } => push_tool(items, call_id, name, arg),
        ResponseItem::FunctionCallOutput {
            call_id, output, ..
        }
        | ResponseItem::CustomToolCallOutput {
            call_id, output, ..
        } => {
            let text = match output {
                FunctionOutputBody::Text(t) => Cow::Borrowed(t.as_ref()),
                FunctionOutputBody::Content(p) => {
                    Cow::Owned(serde_json::to_string(p).unwrap_or_default())
                }
            };
            push_tool_result(items, call_id, &text);
        }
        _ => {}
    }
}

fn transcript_item(item: &Value, items: &mut Vec<TranscriptItem>) {
    match item["type"].as_str() {
        Some("message") => {
            let role = item["role"].as_str();
            for c in item["content"].as_array().into_iter().flatten() {
                let Some(text) = c["text"].as_str().filter(|t| !t.is_empty()) else {
                    continue;
                };
                match (role, c["type"].as_str()) {
                    (Some("user"), Some("input_text")) if !is_injected_context(text) => {
                        items.push(TranscriptItem::User(text.into()));
                    }
                    (Some("assistant"), _) => items.push(TranscriptItem::Assistant(text.into())),
                    _ => {}
                }
            }
        }
        Some("reasoning") => {
            for s in item["summary"].as_array().into_iter().flatten() {
                if let Some(t) = s["text"].as_str().filter(|t| !t.is_empty()) {
                    items.push(TranscriptItem::Reasoning(t.into()));
                }
            }
        }
        Some(kind @ ("function_call" | "custom_tool_call")) => {
            let key = if kind == "function_call" {
                "arguments"
            } else {
                "input"
            };
            push_tool(
                items,
                item["call_id"].as_str().unwrap_or_default(),
                item["name"].as_str().unwrap_or_default(),
                item[key].as_str().unwrap_or_default(),
            );
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            let out = item["output"]
                .as_str()
                .map_or_else(|| item["output"].to_string(), str::to_owned);
            push_tool_result(items, item["call_id"].as_str().unwrap_or_default(), &out);
        }
        _ => {}
    }
}

fn steer_fact(turn: &str, steer: &UnfinishedSteer, after: Option<u32>) -> Result<SeedFact> {
    let meta = after.map_or(Value::Null, |a| serde_json::json!({ PENDING_AFTER: a }));
    Ok(Fact::Input(Input {
        turn: turn.to_owned(),
        kind: InputKind::Steer {
            message_id: steer.message_id.clone(),
        },
        value: raw_val(&steer.input)?,
        metadata: raw_val(&meta)?,
        hand: None,
        first: None,
        session_id: None,
        item_id: None,
    }))
}

fn steer_items(turn: &str, steer: &UnfinishedSteer) -> Result<Vec<ResponseItem>> {
    let prompt: Prompt = from_json(steer.input.clone())?;
    let content = fold::text_content(&prompt.instruction).ok_or_else(|| {
        Error::InvalidState("a Codex unfinished turn holds a steer with media".to_owned())
    })?;
    Ok(crate::model::prompt_messages(&prompt, content)
        .into_iter()
        .enumerate()
        .map(|(at, mut item)| {
            if let Some(prefix) = item.id_prefix() {
                let name = format!("{turn}/{}/{at}", steer.index);
                let mut bytes = *nanocode_platform::Uuid::new_v5(
                    &nanocode_platform::Uuid::from_u128(0),
                    name.as_bytes(),
                )
                .as_bytes();
                bytes[6] = (bytes[6] & 0x0f) | 0x70;
                item.set_id(Some(ResponseItemId::with_suffix(
                    prefix,
                    nanocode_platform::Uuid::from_bytes(bytes),
                )));
            }
            item
        })
        .collect())
}

fn steered(turn: &str, steer: &UnfinishedSteer) -> Result<[SeedFact; 2]> {
    Ok([
        steer_fact(turn, steer, None)?,
        seed(turn, CodexDecision::Items(steer_items(turn, steer)?))?,
    ])
}

fn effect_result_fact(call_id: String, output: Box<RawValue>) -> SeedFact {
    Fact::EffectResult(EffectResult {
        call_id,
        output,
        duration_ns: None,
        status: None,
        tool: None,
        structured_result: None,
    })
}

async fn unfinished_facts(
    reader: PayloadReader<'_>,
    held: &[Value],
    unfinished: &UnfinishedTurn,
) -> Result<Vec<SeedFact>> {
    let invalid = |what: &str| Error::InvalidState(format!("a Codex unfinished turn: {what}"));
    let turn = &unfinished.turn;
    let from = u32::try_from(held.len()).map_err(|e| invalid(&e.to_string()))?;
    let (mut models, mut calls) = (Vec::new(), Vec::new());
    for step in &unfinished.steps {
        match step.kind.as_str() {
            "model_call" => {
                let idx = step
                    .key
                    .strip_prefix("model-")
                    .and_then(|s| s.parse::<u32>().ok())
                    .ok_or_else(|| invalid("a model step has no index"))?;
                models.push((idx, step));
            }
            "tool_call" => calls.push(step),
            other => return Err(invalid(&format!("a step of kind {other}"))),
        }
    }
    models.sort_by_key(|(idx, _)| *idx);
    let find_call = |id: &str| {
        calls
            .iter()
            .find(|c| c.input["call_id"].as_str() == Some(id))
    };
    let (mut pre, mut facts, mut sent, mut history) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut splicing = unfinished.continuation.is_some();
    if let Some(cont) = unfinished.continuation.clone() {
        history = context::continuation_history(reader, cont).await?;
        sent = history
            .iter()
            .skip(held.len() + 1)
            .filter(|i| i["type"] == "message" && i["role"] == "user")
            .map(|i| {
                i["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|p| p["type"] == "input_text")
                    .filter_map(|p| p["text"].as_str().map(str::to_owned))
                    .collect::<Vec<_>>()
            })
            .collect();
    }
    let mut steers = Vec::new();
    for steer in &unfinished.steers {
        let prompt: Prompt = from_json(steer.input.clone())?;
        let text = fold::instruction_text(&prompt.instruction);
        match sent.iter().position(|h| *h == text) {
            Some(at) => drop(sent.remove(at)),
            None => steers.push(steer),
        }
    }
    let (mut open, mut unresolved, mut inflight) =
        (false, Vec::new(), unfinished.retired_model_calls + 1);
    for (index, model) in &models {
        let (bound, rest): (Vec<_>, Vec<_>) = steers
            .into_iter()
            .partition(|s| s.model_call.is_some_and(|c| c <= *index));
        steers = rest;
        for steer in bound {
            if splicing {
                pre.push(steer_fact(turn, steer, None)?);
                for item in steer_items(turn, steer)? {
                    history.push(to_json(item)?);
                }
            } else {
                facts.extend(steered(turn, steer)?);
            }
        }
        let Some(output) = &model.output else {
            open = true;
            splicing = false;
            inflight = *index;
            continue;
        };
        if open {
            return Err(invalid("a model call follows an unsettled tool round"));
        }
        inflight = index + 1;
        let json = serde_json::to_string(output).map_err(Error::InvalidPayload)?;
        let receipt: Value = serde_json::from_str(&context::restore_receipt(reader, json).await?)
            .map_err(Error::InvalidPayload)?;
        let response = &receipt["response"];
        let output = response["output_items"]
            .as_array()
            .ok_or_else(|| invalid("its model call holds no output"))?;
        let settled: Option<Vec<&Value>> = output
            .iter()
            .filter_map(|i| i["call_id"].as_str())
            .map(|id| find_call(id).and_then(|c| c.output.as_ref()))
            .collect();
        if splicing && let Some(settled) = settled {
            history.extend(output.iter().cloned());
            for (receipt, id) in settled
                .into_iter()
                .zip(output.iter().filter_map(|i| i["call_id"].as_str()))
            {
                let outputs = receipt["response_items"]
                    .as_array()
                    .ok_or_else(|| invalid("a settled call holds no response items"))?;
                for (at, out) in outputs.iter().enumerate() {
                    if let Some(folded) = crate::client::session::folded_item(
                        from_json(out.clone())?,
                        crate::client::session::TOOL_OUTPUT_TOKEN_LIMIT,
                        &format!("{id}:{at}"),
                    ) {
                        history.push(to_json(folded)?);
                    }
                }
            }
            continue;
        }
        splicing = false;
        let model_out = unfinished.first
            + (pre.len() + usize::from(unfinished.continuation.is_some()) + facts.len()) as u64;
        facts.push(Fact::ModelOut(ModelOut {
            turn: turn.clone(),
            response: raw_val(&serde_json::json!({"id": response["id"], "output": output}))?,
            content: None,
            duration_ns: None,
            attempt: None,
            time_to_first_event_ns: None,
            time_to_first_output_ns: None,
            replayed: false,
        }));
        let mut results = Vec::new();
        for (block, item) in output.iter().enumerate() {
            let Some(call_id) = item["call_id"].as_str() else {
                continue;
            };
            let Some(step) = find_call(call_id) else {
                continue;
            };
            let name = step.input["name"]
                .as_str()
                .ok_or_else(|| invalid("a call has no name"))?;
            facts.push(Fact::Intent(Intent {
                turn: Some(turn.clone()),
                call_id: call_id.to_owned(),
                tool: crate::client::tower::qualified_tool_name(
                    name,
                    step.input["namespace"].as_str(),
                ),
                target: IntentTarget::ToolUse(BlockRef {
                    model_out,
                    block: u32::try_from(block).map_err(|e| invalid(&e.to_string()))?,
                }),
                cell: false,
            }));
            let Some(receipt) = &step.output else {
                open = true;
                unresolved.push(call_id.to_owned());
                continue;
            };
            let body = receipt["response_items"]
                .as_array()
                .and_then(|items| items.first())
                .map(|item| item["output"].clone())
                .ok_or_else(|| invalid("a settled call holds no output"))?;
            let success = receipt["success"]
                .as_bool()
                .ok_or_else(|| invalid("a settled call holds no success"))?;
            results.push(effect_result_fact(
                call_id.to_owned(),
                wire_raw(
                    from_json(body)?,
                    success,
                    from_json(receipt["metadata"].clone())?,
                )?,
            ));
        }
        facts.extend(results);
    }
    let reissued = models.last().is_none_or(|(_, m)| m.output.is_none());
    let (later, placed): (Vec<_>, Vec<_>) = steers
        .into_iter()
        .partition(|s| reissued && s.accepted_after >= inflight);
    if !placed.is_empty() {
        let unknown = wire_raw(
            ToolOutputBody::Text(crate::model::UNKNOWN_OUTCOME.into()),
            false,
            None,
        )?;
        for call_id in unresolved {
            facts.push(effect_result_fact(call_id, unknown.clone()));
        }
    }
    for steer in placed {
        facts.extend(steered(turn, steer)?);
    }
    for steer in later {
        facts.push(steer_fact(turn, steer, Some(1))?);
    }
    if unfinished.continuation.is_some() {
        let items: Vec<ResponseItem> = history.into_iter().map(from_json).collect::<Result<_>>()?;
        pre.push(seed(
            turn,
            CodexDecision::Splice {
                from: 0,
                to: from + 1,
                items,
            },
        )?);
    }
    pre.extend(facts);
    Ok(pre)
}

async fn hydrate(
    reader: PayloadReader<'_>,
    stored: Value,
    read: &mut HashSet<String>,
) -> Result<Value> {
    let (h, keys) = context::load_hydrated_with_keys(reader, from_json(stored)?).await?;
    read.extend(keys);
    to_json(h.snapshot)
}

async fn advance(
    reader: PayloadReader<'_>,
    stored: Value,
    read: &mut HashSet<String>,
    previous: Previous,
) -> Result<Advanced> {
    let earlier = previous
        .hydrated
        .or_else(|| previous.checkpoint.hydrated().cloned())
        .and_then(Hydrated::take::<context::HydratedSnapshot>);
    let Some(earlier) = earlier else {
        let (cp, h) = load_typed(reader, stored, read).await?;
        return Ok(Advanced::whole(cp, Some(h)));
    };
    let adv = context::advance_snapshot(reader, from_json(stored)?, earlier).await?;
    read.extend(adv.keys);
    let (checkpoint, hydrated) = typed(adv.hydrated)?;
    Ok(Advanced {
        checkpoint,
        hydrated: Some(hydrated),
        whole: false,
        reused: adv.reused,
        decoded: adv.decoded,
    })
}

fn typed(hydrated: context::HydratedSnapshot) -> Result<(Checkpoint, Hydrated)> {
    let head = to_json(hydrated.snapshot.without_context())?;
    let hydrated = Hydrated::rendering(hydrated);
    Ok((Checkpoint::typed(head, hydrated.clone()), hydrated))
}

impl RenderCheckpoint for context::HydratedSnapshot {
    fn render(&self) -> Result<Value> {
        to_json(&self.snapshot)
    }
}

fn is_injected_context(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("<environment_context")
        || t.starts_with("<user_instructions")
        || t.starts_with("# AGENTS.md")
}
