use crate::driver::{Inner, Progress, State, Turn};
use crate::facts::AntigravityFacts;
use crate::fold::{AntigravityDecision, AntigravityFold, Compaction, Counters, Resumed, Summary};
use crate::sim::{Mutation, mutated};
use nanocode_agent_core::{NanocodeError, Result, input::Prompt};
use nanocode_backend_antigravity_client::{Content, InlineData, Part};
use nanocode_durability::facts::{
    Base, Decision, EffectResult, Fact, FoldError, Input, InputKind, Intent, IntentTarget,
    ModelOut, OwnedFact,
};
use nanocode_tool_host::{
    ToolOutput,
    contract::{ToolOutputBody, ToolOutputContent},
};
use nanocode_types::ImageDetail;
use serde::Serialize;
use serde_json::{Value, json, value::RawValue};
use std::sync::Arc;

const SETTINGS_CHANGE: &str = "<USER_SETTINGS_CHANGE>";

fn policy(error: impl std::fmt::Display) -> NanocodeError {
    NanocodeError::InvalidExecutionPolicy(error.to_string())
}

fn raw(value: &impl Serialize) -> Result<Box<RawValue>> {
    serde_json::value::to_raw_value(value)
        .map_err(|error| policy(format!("an antigravity fact does not encode: {error}")))
}

pub(crate) fn model_out_fact<D>(turn: &str, response: Box<RawValue>) -> OwnedFact<D> {
    Fact::ModelOut(ModelOut {
        turn: turn.to_owned(),
        response,
        content: None,
        duration_ns: None,
        attempt: None,
        time_to_first_event_ns: None,
        time_to_first_output_ns: None,
        replayed: false,
    })
}

pub(crate) fn input_fact<D>(
    turn: &str,
    kind: InputKind,
    value: Box<RawValue>,
    metadata: Box<RawValue>,
) -> OwnedFact<D> {
    Fact::Input(Input {
        turn: turn.to_owned(),
        kind,
        value,
        metadata,
        hand: None,
        first: None,
        session_id: None,
        item_id: None,
    })
}

fn decided(
    facts: &AntigravityFacts,
    turn: &str,
    decision: AntigravityDecision,
) -> Result<OwnedFact<AntigravityDecision>> {
    decided_by(facts.keeps_only_facts(), turn, decision)
}

pub(crate) fn decided_by(
    only: bool,
    turn: &str,
    decision: AntigravityDecision,
) -> Result<OwnedFact<AntigravityDecision>> {
    let gated = matches!(
        decision,
        AntigravityDecision::Settings { .. }
            | AntigravityDecision::Compacting(_)
            | AntigravityDecision::Template(_)
    ) && !mutated(Mutation::FactsCompactionSpliced);
    if !only || gated {
        return Ok(Fact::Decision(Decision::Backend(decision)));
    }
    Ok(input_fact(
        turn,
        InputKind::Harness,
        raw(&decision)?,
        raw(&())?,
    ))
}

fn index(at: usize) -> Result<u32> {
    u32::try_from(at).map_err(|_| policy("antigravity contents outgrow u32 entries"))
}

fn prompted(text: &str, added: &[Content]) -> Option<AntigravityDecision> {
    if mutated(Mutation::FactsPromptTwice) {
        return None;
    }
    added.iter().enumerate().find_map(|(at, content)| {
        let [part] = content.parts.as_slice() else {
            return None;
        };
        let rendered = part.text.as_deref().filter(|_| content.role == "user")?;
        if *part != Part::text(rendered.to_owned()) {
            return None;
        }
        let (time, settings) = crate::prompts::request_parts(text, rendered)?;
        Some(AntigravityDecision::Prompted {
            before: added[..at].to_vec(),
            time,
            settings,
            after: added[at + 1..].to_vec(),
        })
    })
}

fn body(part: &Part) -> Option<&str> {
    part.function_response
        .as_ref()?
        .response
        .as_object()?
        .values()
        .next()?
        .as_str()
}

fn appended(held: &Content, sent: &Content, after: &[Content]) -> Option<AntigravityDecision> {
    if mutated(Mutation::FactsRoundSpliced)
        || held.role != sent.role
        || held.parts.len() != sent.parts.len()
    {
        return None;
    }
    let (last, earlier) = held.parts.split_last()?;
    let (now, before) = sent.parts.split_last()?;
    if earlier != before {
        return None;
    }
    let suffix = body(now)?.strip_prefix(body(last)?)?;
    let mut extended = last.clone();
    crate::turn::append(
        &mut extended,
        &nanocode_backend_antigravity_tools::system_message(
            nanocode_backend_antigravity_tools::REMINDER,
        ),
    );
    let reminder = body(&extended)?.strip_prefix(body(last)?)?;
    let (text, reminder) = match suffix.strip_suffix(reminder) {
        Some(text) => (text, true),
        None => (suffix, false),
    };
    let mut rebuilt = held.clone();
    (crate::fold::appended_to(&mut rebuilt, text, reminder) && rebuilt == *sent).then(|| {
        AntigravityDecision::Appended {
            text: text.to_owned(),
            reminder,
            after: after.to_vec(),
        }
    })
}

pub(crate) fn decision(
    (contents, prompt): (&[Content], Option<&str>),
    sent: &[Content],
    ready: bool,
) -> Result<Option<AntigravityDecision>> {
    let from = contents
        .iter()
        .zip(sent)
        .take_while(|(left, right)| left == right)
        .count();
    if ready
        && from + 1 == contents.len()
        && let (Some(held), Some(now)) = (contents.get(from), sent.get(from))
        && let Some(decision) = appended(held, now, &sent[from + 1..])
    {
        return Ok(Some(decision));
    }
    if from == contents.len() && ready {
        let added = &sent[from..];
        if added.is_empty() {
            return Ok(None);
        }
        return Ok(Some(
            prompt
                .and_then(|text| prompted(text, added))
                .unwrap_or_else(|| AntigravityDecision::Contents(added.to_vec())),
        ));
    }
    let kept = contents[from..]
        .iter()
        .rev()
        .zip(sent[from..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    Ok(Some(AntigravityDecision::Splice {
        from: index(from)?,
        to: index(contents.len() - kept)?,
        contents: sent[from..sent.len() - kept].to_vec(),
    }))
}

pub(crate) fn call_ids(turn: &str, call_index: u64, parts: &[Part]) -> Vec<String> {
    parts
        .iter()
        .filter_map(|part| part.function_call.as_ref())
        .enumerate()
        .map(|(position, call)| {
            call.id
                .clone()
                .unwrap_or_else(|| format!("{turn}-{call_index}-{position}"))
        })
        .collect()
}

pub(crate) async fn import_base(
    facts: &AntigravityFacts,
    state: &str,
    payload: &Value,
) -> Result<()> {
    if facts.seq().await? != 0 {
        return Ok(());
    }
    facts
        .commit(Fact::Base(Base {
            state: state.to_owned(),
            revision: 0,
            checkpoint: raw(payload)?,
        }))
        .await
        .map(drop)
}

pub(crate) struct SettledResult {
    pub(crate) key: &'static str,
    pub(crate) body: String,
    pub(crate) parts: Vec<Part>,
    pub(crate) raw: bool,
}

pub(crate) fn answer(part: &Part) -> Option<(&'static str, String)> {
    let (key, body) = part
        .function_response
        .as_ref()?
        .response
        .as_object()?
        .iter()
        .next()?;
    let body = body
        .as_str()
        .map_or_else(|| body.to_string(), str::to_owned);
    Some((if key == "error" { "error" } else { "output" }, body))
}

fn media_url(inline: &InlineData) -> String {
    if nanocode_durability::BlobUrl::is_blob_url(&inline.data) {
        inline.data.clone()
    } else {
        format!("data:{};base64,{}", inline.mime_type, inline.data)
    }
}

fn media_content(mime_type: &str, url: String) -> ToolOutputContent {
    if mime_type.starts_with("image/") {
        ToolOutputContent::InputImage {
            image_url: url,
            detail: ImageDetail::Auto,
        }
    } else {
        ToolOutputContent::InputFile {
            file_data: url,
            filename: None,
        }
    }
}

fn tool_output(key: &str, text: &str, parts: &[Part]) -> ToolOutput {
    if parts.is_empty() {
        return if key == "error" {
            ToolOutput::error(text)
        } else {
            ToolOutput::text(text)
        };
    }
    let mut items = Vec::with_capacity(parts.len() + 1);
    if !text.is_empty() {
        items.push(ToolOutputContent::InputText {
            text: text.to_owned(),
        });
    }
    for part in parts {
        if let Some(inline) = &part.inline_data {
            items.push(media_content(&inline.mime_type, media_url(inline)));
        }
    }
    let mut output = if key == "error" {
        ToolOutput::error("")
    } else {
        ToolOutput::text("")
    };
    output.output = ToolOutputBody::Content(items);
    output
}

pub(crate) fn event_result(text: &str, parts: &[Part]) -> Value {
    if parts.is_empty() || mutated(Mutation::ToolResultPartsDropped) {
        return Value::String(text.to_owned());
    }
    let mut items = Vec::with_capacity(parts.len() + 1);
    if !text.is_empty() {
        items.push(json!(ToolOutputContent::InputText {
            text: text.to_owned(),
        }));
    }
    for part in parts {
        if let Some(text) = &part.text {
            items.push(json!(ToolOutputContent::InputText { text: text.clone() }));
        }
        if let Some(inline) = &part.inline_data {
            let bytes = inline.data.len();
            let omitted = bytes > crate::images::EVENT_INLINE_BYTES
                && !nanocode_durability::BlobUrl::is_blob_url(&inline.data)
                && !mutated(Mutation::ToolResultBase64Kept);
            let url = if omitted {
                crate::images::redacted_data_url(&inline.mime_type, bytes)
            } else {
                media_url(inline)
            };
            let mut item = json!(media_content(&inline.mime_type, url));
            if omitted && let Some(object) = item.as_object_mut() {
                object.insert("encoded_bytes".to_owned(), Value::from(bytes));
            }
            items.push(item);
        }
    }
    Value::Array(items)
}

fn last_model_message(contents: &[Content]) -> String {
    contents
        .iter()
        .rev()
        .take_while(|content| {
            content.role == "model"
                || !content.parts.iter().any(|part| {
                    part.text
                        .as_deref()
                        .and_then(crate::durability::requested_text)
                        .is_some()
                })
        })
        .filter(|content| content.role == "model")
        .map(|content| crate::turn::visible(&content.parts))
        .find(|text| !text.is_empty())
        .unwrap_or_default()
}

impl Inner {
    pub(crate) async fn recorded(&self, turn: &str, call: u32) -> Result<bool> {
        let Some(facts) = &self.config.facts else {
            return Ok(false);
        };
        let turn = turn.to_owned();
        facts.read(move |fold| fold.answered(&turn, call)).await
    }

    pub(crate) async fn sync_facts(&self, turn: &str, contents: &Arc<Vec<Content>>) -> Result<()> {
        let Some(facts) = &self.config.facts else {
            return Ok(());
        };
        if mutated(Mutation::FactSyncSkipped) {
            return Ok(());
        }
        self.sync_template(facts, turn).await?;
        if facts.keeps_only_facts() {
            self.sync_settings(facts, turn).await?;
        }
        let stale = Arc::clone(contents);
        let changed = facts
            .read(move |fold| {
                decision((fold.contents(), None), &stale, fold.ready()).map(|now| now.is_some())
            })
            .await??;
        if !changed {
            return Ok(());
        }
        let sent = Arc::clone(contents);
        let only = facts.keeps_only_facts();
        let turn = turn.to_owned();
        facts
            .commit_with(Arc::new(move |fold| {
                let prompt = fold.prompted(&turn).filter(|_| only);
                decision((fold.contents(), prompt), &sent, fold.ready())
                    .and_then(|now| now.map(|now| decided_by(only, &turn, now)).transpose())
                    .map_err(|error| FoldError::Encode(error.to_string()))
            }))
            .await
            .map(drop)
    }

    async fn fact_summary(
        &self,
        turn: &str,
        (text, counters): (String, Counters),
        requests: Vec<String>,
        within: bool,
    ) -> Result<()> {
        let Some(facts) = &self.config.facts else {
            return Ok(());
        };
        self.sync_template(facts, turn).await?;
        self.sync_settings(facts, turn).await?;
        let open = turn.to_owned();
        let (call, placed_steers) = facts
            .read(move |fold| {
                (
                    within.then(|| fold.answered_call(&open)).flatten(),
                    fold.placed_steers(),
                )
            })
            .await?;
        let compaction = Compaction::new(
            requests,
            (self.config.model.clone(), self.thinking()),
            self.fast_mode(),
            (within.then(|| turn.to_owned()), call),
            placed_steers,
        );
        facts
            .commit(decided(
                facts,
                turn,
                AntigravityDecision::Compacting(compaction),
            )?)
            .await?;
        let summary = Summary {
            text,
            counters: Some(counters),
        };
        facts
            .commit(model_out_fact(turn, raw(&summary)?))
            .await
            .map(drop)
    }

    async fn commit_decision(
        facts: &AntigravityFacts,
        turn: &str,
        decision: AntigravityDecision,
    ) -> Result<()> {
        facts
            .commit(decided(facts, turn, decision)?)
            .await
            .map(drop)
    }

    async fn sync_template(&self, facts: &AntigravityFacts, turn: &str) -> Result<()> {
        if facts.read(|fold| fold.template().is_some()).await? {
            return Ok(());
        }
        Self::commit_decision(
            facts,
            turn,
            AntigravityDecision::Template(self.config.pinned_template.clone()),
        )
        .await
    }

    async fn sync_settings(&self, facts: &AntigravityFacts, turn: &str) -> Result<()> {
        let (model, thinking, fast_mode) =
            (self.config.model.clone(), self.thinking(), self.fast_mode());
        let held = model.clone();
        if !facts
            .read(move |fold| {
                fold.settings() != Some(&(held, thinking)) || fold.fast_mode() != fast_mode
            })
            .await?
        {
            return Ok(());
        }
        Self::commit_decision(
            facts,
            turn,
            AntigravityDecision::Settings {
                model,
                thinking,
                fast_mode,
            },
        )
        .await
    }

    pub(crate) async fn seed_fork(&self) -> Result<()> {
        let facts = self
            .config
            .facts
            .as_ref()
            .ok_or(NanocodeError::BackendContract {
                detail: "a facts-only fork carries a fact log",
            })?;
        let settled = self.settled.get();
        facts
            .seed_fork(&settled.contents, self.inherited_requests(&settled))
            .await
    }

    fn inherited_requests<'a>(&self, state: &'a State) -> &'a [String] {
        if mutated(Mutation::FactsForkRequestsDropped) {
            return &[];
        }
        let inherited = crate::fold::inherited(&state.requests, &state.contents);
        let keep = self.profile.get().max_user_requests;
        &inherited[inherited.len().saturating_sub(keep)..]
    }

    pub(crate) async fn sync_inherited(&self, turn: &str, state: &State) -> Result<()> {
        let Some(facts) = self.only_facts() else {
            return Ok(());
        };
        let kept = self.inherited_requests(state);
        if kept.is_empty() || !facts.read(AntigravityFold::inherits).await? {
            return Ok(());
        }
        self.fact_requests(turn, kept).await
    }

    async fn fact_requests(&self, turn: &str, requests: &[String]) -> Result<()> {
        let Some(facts) = self.only_facts() else {
            return Ok(());
        };
        facts
            .commit(decided(
                facts,
                turn,
                AntigravityDecision::Requests(requests.to_vec()),
            )?)
            .await
            .map(drop)
    }

    pub(crate) async fn fact_steer(
        &self,
        turn: &str,
        message_id: &str,
        prompt: &Prompt,
    ) -> Result<()> {
        let Some(facts) = self.only_facts() else {
            return Ok(());
        };
        if mutated(Mutation::FactsSteerUnwritten)
            || crate::control::held_steer(facts, message_id)
                .await?
                .is_some()
        {
            return Ok(());
        }
        facts
            .commit(input_fact(
                turn,
                InputKind::Steer {
                    message_id: Some(message_id.to_owned()),
                },
                raw(prompt)?,
                raw(&Value::Null)?,
            ))
            .await
            .map(drop)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "records model output with optional timing"
    )]
    pub(crate) async fn fact_model(
        &self,
        turn: &str,
        call: u32,
        parts: &[Part],
        ids: &[String],
        (counters, output_tokens): (Counters, u64),
        duration_ns: Option<u64>,
        time_to_first_event_ns: Option<u64>,
        time_to_first_output_ns: Option<u64>,
    ) -> Result<()> {
        let Some(facts) = &self.config.facts else {
            return Ok(());
        };
        let reply = if facts.keeps_only_facts() {
            json!({"call": call, "parts": parts, "ids": ids, "counters": counters, "output_tokens": output_tokens})
        } else {
            json!({"call": call, "parts": parts, "ids": ids})
        };
        facts
            .commit(Fact::ModelOut(ModelOut {
                turn: turn.to_owned(),
                response: raw(&reply)?,
                content: None,
                duration_ns,
                attempt: Some("1".to_owned()),
                time_to_first_event_ns,
                time_to_first_output_ns,
                replayed: false,
            }))
            .await
            .map(drop)
    }

    pub(crate) async fn undispatched(&self, call_id: &str, replayed: bool) -> Result<bool> {
        let Some(facts) = &self.config.facts else {
            return Ok(false);
        };
        let id = call_id.to_owned();
        let intended = facts
            .read(move |fold| fold.open_call(&id).map(|call| call.intended))
            .await?;
        let redispatches = facts.keeps_only_facts() && mutated(Mutation::FactsRedispatches);
        Ok(match intended {
            Some(false) => true,
            Some(true) => (facts.proves_undispatched() && !replayed) || redispatches,
            None => false,
        })
    }

    pub(crate) async fn fact_intent(
        &self,
        turn: &str,
        call_id: &str,
        tool: &str,
        allow_intended: bool,
    ) -> Result<()> {
        let cell = self.config.nano.is_cell(tool);
        let Some(facts) = &self.config.facts else {
            return Ok(());
        };
        let id = call_id.to_owned();
        let open = facts
            .read(move |fold| fold.open_call(&id).map(|call| (call.block, call.intended)))
            .await?;
        let block = match open {
            Some((block, false)) => block,
            Some((_, true)) if allow_intended || facts.proves_undispatched() => return Ok(()),
            _ => {
                return Err(policy(
                    "the antigravity fact log holds no open call for a tool about to run",
                ));
            }
        };
        facts
            .commit(Fact::Intent(Intent {
                turn: Some(turn.to_owned()),
                call_id: call_id.to_owned(),
                tool: tool.to_owned(),
                target: IntentTarget::ToolUse(block),
                cell,
            }))
            .await
            .map(drop)
    }

    pub(crate) async fn fact_result(
        &self,
        call_id: &str,
        (key, body): (&str, &str),
        parts: &[Part],
        wrapped: Option<&(String, crate::fold::Wrap)>,
        tool_name: Option<&str>,
        tool_duration_ns: Option<u64>,
    ) -> Result<()> {
        let Some(facts) = &self.config.facts else {
            return Ok(());
        };
        let id = call_id.to_owned();
        let only = facts.keeps_only_facts();
        if !facts
            .read(move |fold| {
                fold.open_call(&id)
                    .is_some_and(|call| (only || call.intended) && !call.answered)
            })
            .await?
        {
            return Ok(());
        }
        let wrapped = wrapped.filter(|_| only && !mutated(Mutation::FactsResultFormatted));
        let text = wrapped.map_or(body, |(raw, _)| raw.as_str());
        let mut wire = tool_output(key, text, parts).into_wire().map_err(policy)?;
        wire.metadata = match wrapped {
            Some((_, wrap)) => Some(wrap.metadata().map_err(policy)?),
            None if only => {
                Some(RawValue::from_string(crate::fold::FORMATTED.to_owned()).map_err(policy)?)
            }
            None => None,
        };
        facts
            .commit(Fact::EffectResult(EffectResult {
                call_id: call_id.to_owned(),
                output: raw(&wire)?,
                duration_ns: tool_duration_ns,
                status: Some(
                    if key == "error" {
                        "failed"
                    } else {
                        "completed"
                    }
                    .to_owned(),
                ),
                tool: tool_name.map(str::to_owned),
                structured_result: None,
            }))
            .await
            .map(drop)
    }

    pub(crate) async fn settled_result(&self, call_id: &str) -> Result<Option<SettledResult>> {
        let Some(facts) = &self.config.facts else {
            return Ok(None);
        };
        let id = call_id.to_owned();
        facts
            .read(move |fold| {
                let raw = fold.raw(&id);
                let settled = fold.settled(&id)?;
                let (key, body) = answer(settled)?;
                let parts = settled
                    .function_response
                    .as_ref()
                    .map(|response| response.parts.clone())
                    .unwrap_or_default();
                Some(SettledResult {
                    key,
                    body,
                    parts,
                    raw,
                })
            })
            .await
    }

    pub(crate) async fn abandon_calls(&self, ids: &[String], answer: &str) -> Result<()> {
        let Some(facts) = &self.config.facts else {
            return Ok(());
        };
        for id in ids {
            let call = id.clone();
            if !facts
                .read(move |fold| {
                    fold.open_call(&call)
                        .is_some_and(|call| call.intended && !call.answered)
                })
                .await?
            {
                continue;
            }
            if self
                .config
                .nano
                .abandon(id)
                .await
                .map_err(policy)?
                .is_some()
            {
                facts.refresh().await?;
            }
            self.fact_result(id, ("error", answer), &[], None, None, None)
                .await?;
        }
        Ok(())
    }

    pub(crate) fn folded(&self, resumed: Resumed, turn: Option<&Turn>) -> State {
        let unseeded = mutated(Mutation::FactsTurnUnseeded);
        let counters = resumed.counters.filter(|_| !unseeded).unwrap_or_default();
        let settings_sent = counters.settings_sent
            || resumed
                .contents
                .iter()
                .flat_map(|c| c.parts.iter())
                .filter_map(|p| p.text.as_deref())
                .any(|text| text.contains(SETTINGS_CHANGE));
        let mut state = State {
            transcript: self.config.logs.is_some().then(|| resumed.contents.clone()),
            contents: Arc::new(resumed.contents),
            step: counters.step,
            calls: counters.calls,
            streak: counters.streak,
            requests: resumed.requests,
            settings_sent,
            prompt_tokens: counters.prompt_tokens,
            last_execution: (counters.executions > 0).then(|| {
                crate::harness::new_id(&format!(
                    "{}-execution-{}-folded",
                    self.config.session, counters.executions
                ))
            }),
            executions: counters.executions,
            operation: None,
            progress: Progress::default(),
        };
        let round: Option<Vec<Part>> = resumed.round.map(|round| {
            round
                .into_iter()
                .map(|(part, recovered)| {
                    if !recovered {
                        return part;
                    }
                    let (Some(resp), Some((key, body))) =
                        (part.function_response.as_ref(), answer(&part))
                    else {
                        return part;
                    };
                    let (key, body, _) = self.formatted(&resp.name, key, body);
                    let mut formatted =
                        Part::response_with_parts(resp.name.clone(), key, body, resp.parts.clone());
                    if let Some(held) = formatted.function_response.as_mut() {
                        held.id.clone_from(&resp.id);
                    }
                    formatted
                })
                .collect()
        });
        if let Some(round) = &round {
            state.step += u64::try_from(round.len()).unwrap_or(u64::MAX);
        }
        let Some(turn) = turn else {
            if let Some(round) = round {
                state.progress.responses = round;
                state.close_calls(crate::turn::INTERRUPTED);
            }
            state.settle();
            return state;
        };
        let round = match round {
            Some(round) if mutated(Mutation::FactsRoundUnreplayed) => {
                state.progress.responses = round;
                state.close_calls(crate::turn::INTERRUPTED);
                None
            }
            round => round,
        };
        let answered = resumed
            .answered
            .filter(|(answered, _)| *answered == turn.id)
            .map(|(_, call)| call);
        state.operation = Some(turn.id.clone());
        state.progress = Progress {
            calls: answered.unwrap_or(0),
            usage: answered.map(|_| counters.usage).unwrap_or_default(),
            responses: round.unwrap_or_default(),
            message: last_model_message(&state.contents),
            ..Progress::default()
        };
        state
    }

    pub(crate) async fn resumes(&self, id: &str) -> Result<bool> {
        let Some(facts) = self.only_facts() else {
            return Ok(false);
        };
        if mutated(Mutation::FactsResumeExecutes) {
            return Ok(false);
        }
        let id = id.to_owned();
        facts
            .read(move |fold| fold.open_turn() == Some(id.as_str()))
            .await
    }

    pub(crate) async fn facts_resumed(&self, turn: &Turn, prompt: &Prompt) -> Result<State> {
        let Some(facts) = &self.config.facts else {
            return Ok(self.settled_state());
        };
        let id = turn.id.clone();
        let Some(resumed) = facts
            .read(move |fold| (fold.open_turn() == Some(id.as_str())).then(|| fold.resumed()))
            .await?
        else {
            return Ok(self.settled_state());
        };
        let instruction_revision = resumed
            .instruction_revision
            .or_else(|| prompt.instruction_revision());
        let mut state = self.folded(resumed, Some(turn));
        state.progress.instruction_revision = instruction_revision;
        Ok(state)
    }

    pub(crate) async fn fact_compacted(
        &self,
        turn: &str,
        state: &State,
        within: bool,
    ) -> Result<()> {
        if !self.facts_only() {
            return Ok(());
        }
        let keep = self.profile.get().max_user_requests;
        let kept = &state.requests[state.requests.len().saturating_sub(keep)..];
        let summary = match state.contents.as_slice() {
            [content] if !mutated(Mutation::FactsCompactionSpliced) => {
                match content.parts.as_slice() {
                    [part] if *part == Part::text(part.text.clone().unwrap_or_default()) => {
                        part.text.clone()
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        match summary {
            Some(summary) => {
                self.fact_summary(turn, (summary, state.counters(None)), kept.to_vec(), within)
                    .await
            }
            None => {
                self.fact_requests(turn, kept).await?;
                self.sync_facts(turn, &state.contents).await
            }
        }
    }

    pub(crate) async fn close_folded_round(&self) -> Result<()> {
        let Some(facts) = self.only_facts() else {
            return Ok(());
        };
        let ids = facts.read(AntigravityFold::unanswered).await?;
        self.abandon_calls(&ids, crate::turn::INTERRUPTED).await
    }
}
