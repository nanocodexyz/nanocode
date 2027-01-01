use super::*;
use crate::durability::{CodexDecision, CodexFacts, CodexFold, Settings};
use nanocode_durability::facts::{
    Decision, EffectResult, Fact, FoldError, Input, InputKind, Intent, IntentTarget, ModelOut,
    OwnedFact,
};
use nanocode_tool_host::contract::ToolOutputWire;

fn encode_err(e: serde_json::Error) -> NanocodeError {
    NanocodeError::InvalidExecutionPolicy(format!("a Codex fact does not encode: {e}"))
}

fn raw(value: &impl Serialize) -> Result<Box<RawValue>> {
    serde_json::value::to_raw_value(value).map_err(encode_err)
}

fn to_value(value: &impl Serialize) -> Result<Value> {
    serde_json::to_value(value).map_err(encode_err)
}

fn decided(facts: &CodexFacts, turn: &str, d: CodexDecision) -> Result<OwnedFact<CodexDecision>> {
    decided_by(facts.keeps_only_facts(), turn, d)
}

pub(crate) fn decided_by(
    only: bool,
    turn: &str,
    d: CodexDecision,
) -> Result<OwnedFact<CodexDecision>> {
    Ok(match d {
        CodexDecision::Template { .. } | CodexDecision::Render(_) => {
            Fact::Decision(Decision::Backend(d))
        }
        d if only => Fact::Input(Input {
            turn: turn.to_owned(),
            kind: InputKind::Harness,
            value: raw(&d)?,
            metadata: raw(&())?,
            hand: None,
            first: None,
            session_id: None,
            item_id: None,
        }),
        d => Fact::Decision(Decision::Backend(d)),
    })
}

fn same(left: &ResponseItem, right: &ResponseItem) -> bool {
    let enc =
        |i: &ResponseItem| serde_json::to_vec(i).expect("a Codex response item encodes as JSON");
    enc(left) == enc(right)
}

fn index(at: usize) -> Result<u32> {
    u32::try_from(at).map_err(|_| {
        NanocodeError::InvalidExecutionPolicy("a Codex history outgrows u32 items".into())
    })
}

fn synced_history(fold: &CodexFold, sent: &[&ResponseItem]) -> Result<Option<CodexDecision>> {
    let h = fold.history();
    let from = h.iter().zip(sent).take_while(|(l, r)| same(l, r)).count();
    let kept = h[from..]
        .iter()
        .rev()
        .zip(sent[from..].iter().rev())
        .take_while(|(l, r)| same(l, r))
        .count();
    let owned = |items: &[&ResponseItem]| items.iter().map(|i| (*i).clone()).collect();
    if from == h.len() && fold.ready() {
        return Ok((sent.len() > from).then(|| CodexDecision::Items(owned(&sent[from..]))));
    }
    Ok(Some(CodexDecision::Splice {
        from: index(from)?,
        to: index(h.len() - kept)?,
        items: owned(&sent[from..sent.len() - kept]),
    }))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn sync_model_call(
    facts: &CodexFacts,
    turn: String,
    config: &ModelConfig,
    model: Model,
    effort: Thinking,
    service_tier: ServiceTier,
    defaults: Option<Settings>,
    workspace: &str,
    conversation: &ConversationState,
    factory: &ResponsesAttemptFactory,
    sent: &RequestHistory,
) -> Result<()> {
    let only = facts.keeps_only_facts();
    let mut template = serde_json::Map::new();
    template.insert("model".into(), Value::from(model.as_str()));
    template.insert("service_tier".into(), Value::from(service_tier.as_str()));
    let tool_output_tokens = history_tool_output_tokens(
        model,
        tool_output_tokens(model, config.custom_tool_output_tokens),
    );
    let profile = factory.profile();
    let prefix = profile.shared_prefix();
    let sent_full = sent.full().clone();
    let render = only
        .then(|| {
            let tpl = RenderTemplate::resolve(config, model, effort, service_tier, profile)
                .map_err(|e| {
                    NanocodeError::InvalidExecutionPolicy(format!(
                        "a Codex render template does not encode: {e}"
                    ))
                })?;
            Ok::<_, NanocodeError>((raw(&tpl)?, tpl, profile.logical_turn()))
        })
        .transpose()?;
    let context = only.then(|| {
        (
            workspace.to_owned(),
            (*conversation.canonical_context).clone(),
        )
    });
    let settings = defaults.filter(|_| only);
    let reasoning = only.then(|| conversation.reasoning.clone());
    let continued = (only && config.store_responses).then(|| {
        sent.previous_response_id()
            .map(|id| (id.to_owned(), sent.incremental_start() + prefix.len()))
    });

    let (flags, history_diff, template, prefix, sent_full, render, context, reasoning, continued) =
        facts
            .read(move |fold| {
                let items: Vec<_> = sent_full.iter().collect();
                let history = synced_history(fold, &items);
                let r_diff = render.as_ref().map_or((false, false), |(enc, _, t)| {
                    let held = fold.rendered_template();
                    (
                        held.is_none_or(|(h, _)| {
                            serde_json::to_string(h).ok().as_deref() != Some(enc.get())
                        }),
                        held.is_none_or(|(_, h)| h != *t),
                    )
                });
                let flags = (
                    fold.template() != Some((&template, tool_output_tokens)),
                    !(fold.prefix().len() == prefix.len()
                        && fold.prefix().iter().zip(&*prefix).all(|(l, r)| same(l, r))),
                    context.as_ref().is_some_and(|(ws, i)| {
                        fold.context().is_none_or(|(h, c)| h != ws || !same(c, i))
                    }),
                    settings.is_some() && fold.settings() != settings,
                    reasoning.is_some() && fold.reasoning() != reasoning.as_ref(),
                    r_diff,
                    continued.as_ref().is_some_and(|c| {
                        fold.continued() != c.as_ref().map(|(id, n)| (id.as_str(), *n))
                    }),
                );
                drop(items);
                (
                    flags, history, template, prefix, sent_full, render, context, reasoning,
                    continued,
                )
            })
            .await?;

    let mut decisions = Vec::new();
    if flags.0 {
        decisions.push(CodexDecision::Template {
            request: raw(&template)?,
            tool_output_tokens,
        });
    }
    if flags.1 {
        decisions.push(CodexDecision::Prefix(prefix.to_vec()));
    }
    if flags.2
        && let Some((workspace, item)) = context
    {
        decisions.push(CodexDecision::Context { workspace, item });
    }
    if flags.3
        && let Some(s) = settings
    {
        decisions.push(CodexDecision::Settings(s));
    }
    if flags.4
        && let Some(r) = reasoning
    {
        decisions.push(CodexDecision::Reasoning(r));
    }
    if let Some((_, tpl, logical)) = render {
        if flags.5.0 {
            decisions.push(CodexDecision::Render(Box::new(tpl)));
        }
        if flags.5.1 {
            decisions.push(CodexDecision::LogicalTurn(logical));
        }
    }
    if flags.6
        && let Some(c) = continued
    {
        decisions.push(CodexDecision::Continued(c));
    }
    for d in decisions {
        facts.commit(decided(facts, &turn, d)?).await?;
    }
    let Some(stale) = history_diff? else {
        return Ok(());
    };
    if mutated(Mutation::HistoryDiffedStale) {
        return facts.commit(decided(facts, &turn, stale)?).await.map(drop);
    }
    drop(stale);
    facts
        .commit_with(move |fold| {
            let items: Vec<_> = sent_full.iter().collect();
            synced_history(fold, &items)
                .and_then(|d| d.map(|d| decided_by(only, &turn, d)).transpose())
                .map_err(|e| FoldError::Encode(e.to_string()))
        })
        .await
        .map(drop)
}

fn only_facts(steps: Option<&ExecutionSteps>) -> Option<(&ExecutionSteps, &CodexFacts)> {
    let steps = steps?;
    Some((steps, steps.facts().filter(|f| f.keeps_only_facts())?))
}

pub(super) async fn fact_context_overflow(
    steps: Option<&ExecutionSteps>,
    defaults: Option<Settings>,
) -> Result<()> {
    let Some((steps, facts)) = only_facts(steps) else {
        return Ok(());
    };
    let s = defaults.ok_or_else(|| {
        NanocodeError::InvalidExecutionPolicy("a Codex turn has no session settings".into())
    })?;
    let d = CodexDecision::Settings(s.with_force_compaction(true));
    facts
        .commit(decided(facts, steps.operation_id(), d)?)
        .await
        .map(drop)
}

async fn commit_model_out(
    facts: &CodexFacts,
    turn: String,
    id: Option<&str>,
    model: Option<&str>,
    status: Option<&str>,
    output: Value,
    usage: Option<&Usage>,
    timing: Option<(bool, u64, u32, u64, Option<u64>)>,
) -> Result<()> {
    let mut resp = serde_json::Map::new();
    if let Some(id) = id {
        resp.insert("id".into(), id.into());
    }
    if let Some(model) = model {
        resp.insert("model".into(), model.into());
    }
    if let Some(status) = status.filter(|s| !s.is_empty()) {
        resp.insert("status".into(), status.into());
    }
    resp.insert("output".into(), output);
    if let Some(usage) = usage {
        resp.insert("usage".into(), to_value(usage)?);
    }
    let (replayed, duration_ns, attempt, ttfe, ttfo) = match timing {
        Some((r, d, a, fe, fo)) => (r, Some(d), Some(format!("{a}")), Some(fe), fo),
        None => (false, None, None, None, None),
    };
    facts
        .commit(Fact::ModelOut(ModelOut {
            turn,
            response: raw(&Value::Object(resp))?,
            content: None,
            duration_ns,
            attempt,
            time_to_first_event_ns: ttfe,
            time_to_first_output_ns: ttfo,
            replayed,
        }))
        .await
        .map(drop)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn fact_compaction(
    steps: Option<&ExecutionSteps>,
    logical_turn: u64,
    settings: Option<Settings>,
    history: &RequestHistory,
    pre_turn: bool,
    model: &str,
    status: &str,
    usage: Option<&Usage>,
) -> Result<()> {
    let Some((steps, facts)) = only_facts(steps) else {
        return Ok(());
    };
    let turn = steps.operation_id().to_owned();
    let t2 = turn.clone();
    let compacting = facts
        .read(move |fold| fold.compaction(logical_turn, &t2, settings, pre_turn))
        .await?;
    facts
        .commit(Fact::Decision(Decision::Backend(
            CodexDecision::Compacting(Box::new(compacting)),
        )))
        .await?;
    let output = to_value(&history.full().iter().collect::<Vec<_>>())?;
    let usage = (!mutated(Mutation::CompactionUsageDropped))
        .then_some(usage)
        .flatten();
    commit_model_out(
        facts,
        turn,
        None,
        Some(model),
        Some(status),
        output,
        usage,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn fact_model(
    facts: &CodexFacts,
    turn: &str,
    model: &str,
    resp: &TurnResult,
    replayed: bool,
    duration_ns: u64,
    attempt: u32,
) -> Result<()> {
    let id = resp.id.clone();
    if replayed
        && facts
            .read(move |f| f.previous_response_id() == Some(id.as_str()))
            .await?
    {
        return Ok(());
    }
    commit_model_out(
        facts,
        turn.to_owned(),
        Some(&resp.id),
        Some(model),
        Some(&resp.status),
        to_value(&resp.output_items)?,
        resp.usage.as_ref(),
        Some((
            replayed,
            duration_ns,
            attempt,
            resp.time_to_first_event_ns,
            resp.time_to_first_output_ns,
        )),
    )
    .await
}

pub(super) async fn fact_intent(
    steps: &ExecutionSteps,
    call_id: &str,
    tool: &str,
    cell: bool,
) -> Result<()> {
    let Some(facts) = steps.facts() else {
        return Ok(());
    };
    let id = call_id.to_owned();
    let reconciled = facts.keeps_only_facts() && facts.reconciles();
    let block = match facts
        .read(move |f| f.open_call(&id).map(|c| (c.block, c.intended, c.output)))
        .await?
    {
        Some((block, false, _)) => block,
        Some((_, true, false)) if reconciled => return Ok(()),
        _ => {
            return Err(NanocodeError::InvalidExecutionPolicy(
                "the Codex fact log holds no open call for a tool about to run".into(),
            ));
        }
    };
    facts
        .commit(Fact::Intent(Intent {
            turn: Some(steps.operation_id().to_owned()),
            call_id: call_id.to_owned(),
            tool: tool.to_owned(),
            target: IntentTarget::ToolUse(block),
            cell,
        }))
        .await
        .map(drop)
}

async fn commit_effect(
    facts: &CodexFacts,
    call_id: String,
    tool: String,
    output: ToolOutputBody,
    success: bool,
    status: &str,
    duration_ns: u64,
    metadata: Option<Box<RawValue>>,
    structured_result: Option<Arc<RawValue>>,
) -> Result<()> {
    let wire = ToolOutputWire {
        output,
        success,
        structured_result: None,
        metadata,
        process_trace: None,
    };
    facts
        .commit(Fact::EffectResult(EffectResult {
            call_id,
            output: raw(&wire)?,
            duration_ns: Some(duration_ns),
            status: Some(status.to_owned()),
            tool: Some(tool),
            structured_result,
        }))
        .await
        .map(drop)
}

async fn open_call_tokens(facts: &CodexFacts, call_id: &str) -> Result<Option<usize>> {
    let id = call_id.to_owned();
    let only = facts.keeps_only_facts();
    facts
        .read(move |f| {
            f.open_call(&id)
                .is_some_and(|c| (c.intended || only) && !c.output)
                .then(|| f.tool_output_tokens())
        })
        .await
}

pub(super) async fn fact_result(steps: &ExecutionSteps, c: &CompletedToolCall) -> Result<()> {
    let Some(facts) = steps.facts() else {
        return Ok(());
    };
    let Some(tokens) = open_call_tokens(facts, &c.call_id).await? else {
        return Ok(());
    };
    let output = match &c.output {
        ToolOutputBody::Text(text)
            if facts.keeps_only_facts() && !mutated(Mutation::ResultUntruncated) =>
        {
            crate::client::session::truncated_output(
                &FunctionOutputBody::Text(text.as_str().into()),
                tokens,
            )
            .and_then(|t| match t {
                FunctionOutputBody::Text(text) => Some(ToolOutputBody::Text(text.as_ref().into())),
                FunctionOutputBody::Content(_) => None,
            })
            .unwrap_or_else(|| c.output.clone())
        }
        _ => c.output.clone(),
    };
    let derived = match (&c.output, &c.structured_result) {
        (ToolOutputBody::Text(t), Value::String(v)) => t == v,
        (ToolOutputBody::Text(_), _) => false,
        (ToolOutputBody::Content(_), v) => c.output.structured_result() == *v,
    };
    let structured = match &c.structured_result {
        Value::Null => None,
        _ if derived => None,
        v => Some(Arc::from(raw(v)?)),
    };
    commit_effect(
        facts,
        c.call_id.clone(),
        c.tool.clone(),
        output,
        c.success,
        status(c.success),
        c.duration_ns,
        c.metadata.clone(),
        structured,
    )
    .await
}

pub(super) async fn fact_result_unknown(
    steps: &ExecutionSteps,
    call_id: &str,
    tool: &str,
    output: &ToolOutputBody,
    duration_ns: u64,
) -> Result<bool> {
    let Some(facts) = steps.facts() else {
        return Ok(false);
    };
    if open_call_tokens(facts, call_id).await?.is_none() {
        return Ok(false);
    }
    commit_effect(
        facts,
        call_id.to_owned(),
        tool.to_owned(),
        output.clone(),
        false,
        "unknown",
        duration_ns,
        None,
        None,
    )
    .await?;
    Ok(true)
}

pub(super) async fn fact_rendered(
    steps: &ExecutionSteps,
    call_id: &str,
    items: &[ResponseItem],
) -> Result<()> {
    let Some(facts) = steps.facts() else {
        return Ok(());
    };
    let d = CodexDecision::Rendered {
        call_id: call_id.to_owned(),
        items: items.to_vec(),
    };
    facts
        .commit(decided(facts, steps.operation_id(), d)?)
        .await
        .map(drop)
}

pub(super) async fn settled_output(
    steps: &ExecutionSteps,
    call_id: &str,
) -> Result<Option<ResponseItem>> {
    let Some(facts) = steps.facts() else {
        return Ok(None);
    };
    let id = call_id.to_owned();
    facts.read(move |f| f.settled_output(&id).cloned()).await
}

pub(super) async fn settled_aborts(
    steps: &ExecutionSteps,
    tools: Option<&ToolRuntime>,
    open: Vec<String>,
) -> Result<HashMap<String, ResponseItem>> {
    let Some(facts) = steps.facts() else {
        return Ok(HashMap::new());
    };
    let intended = facts
        .read(move |f| {
            open.into_iter()
                .filter(|id| f.open_call(id).is_some_and(|c| c.intended && !c.output))
                .collect::<Vec<_>>()
        })
        .await?;
    if intended.is_empty() {
        return Ok(HashMap::new());
    }
    let mut abandoned = Vec::new();
    if let Some(tools) = tools {
        for id in &intended {
            if tools
                .abandon(id)
                .await
                .map_err(NanocodeError::InvalidExecutionPolicy)?
                .is_some()
            {
                abandoned.push(id.clone());
            }
        }
    }
    facts.refresh().await?;
    let settled = facts
        .read(move |f| {
            intended
                .iter()
                .filter_map(|id| Some((id.clone(), f.settled_output(id).cloned()?)))
                .collect::<HashMap<_, _>>()
        })
        .await?;
    if abandoned.iter().any(|id| !settled.contains_key(id)) {
        return Err(NanocodeError::InvalidExecutionPolicy(
            "a Codex call the runtime abandoned has no result in its fact log".into(),
        ));
    }
    Ok(settled)
}

pub(super) fn named_outputs(
    call_id: &str,
    tokens: usize,
    items: Vec<ResponseItem>,
) -> Vec<ResponseItem> {
    items
        .into_iter()
        .enumerate()
        .filter_map(|(at, item)| {
            crate::client::session::folded_item(item, tokens, &format!("{call_id}:{at}"))
        })
        .collect()
}
