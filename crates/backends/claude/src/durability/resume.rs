use std::sync::Arc;

use nanocode_agent_core::input::Prompt;
use nanocode_durability_core::{
    Decision, DurableFold, Fact, FoldError, Input, InputKind, OwnedFact,
};
use nanocode_gatelog::{GateStore, Session};
use nanocode_gates::{GateSession, Policy, Resumable, Tools, Workspace, prompt_id};
use nanocode_http::types::header::HeaderMap;
use serde::Deserialize;
use serde_json::value::{RawValue, to_raw_value};

use super::{
    ClaudeDecision, ClaudeExtract, ClaudeFold,
    common::{dbg_err, wire_headers},
};
use crate::PreparedWire;

pub enum Resumed {
    Declined(&'static str),
    Rendered { body: String, headers: HeaderMap },
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

#[derive(Deserialize)]
struct Templated {
    tools: Vec<Named>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum TemplateDecision {
    Rendering { request: Templated },
    Template { request: Templated },
}

fn raw(value: &impl serde::Serialize) -> Result<Box<RawValue>, FoldError> {
    to_raw_value(value).map_err(|error| FoldError::Encode(error.to_string()))
}

fn replay_facts(facts: &[OwnedFact<Box<RawValue>>]) -> Result<(ClaudeFold, u64), FoldError> {
    let mut fold = ClaudeFold::default();
    let mut seq = 0;
    for fact in facts {
        seq += 1;
        let decoded = fact.try_map(
            |json| Ok(json.clone()),
            |decision| {
                serde_json::from_str(decision.get()).map_err(|error| FoldError::Decode {
                    seq,
                    reason: format!("Claude decision does not decode: {error}"),
                })
            },
        )?;
        fold.apply(seq, decoded.seen())?;
    }
    Ok((fold, seq))
}

fn apply_decision(
    fold: &mut ClaudeFold,
    seq: &mut u64,
    decision: ClaudeDecision,
) -> Result<(), FoldError> {
    *seq += 1;
    let fact: OwnedFact<ClaudeDecision> = Fact::Decision(Decision::Backend(decision));
    fold.apply(*seq, fact.seen())
}

pub fn pending_wire(
    facts: Vec<OwnedFact<Box<RawValue>>>,
) -> Result<Option<PreparedWire>, FoldError> {
    let (mut fold, _) = replay_facts(&facts)?;
    if !fold.suspended() {
        return Ok(None);
    }
    if crate::sim::mutated(crate::sim::Mutation::PendingWireDrops) {
        fold.forget_last_message();
    }
    fold.resumed_wire()
}

pub fn resumed_wire(
    facts: Vec<OwnedFact<Box<RawValue>>>,
    turn: &str,
    prompt: &Prompt,
) -> Result<Option<PreparedWire>, FoldError> {
    let (mut fold, mut seq) = replay_facts(&facts)?;
    let input: OwnedFact<ClaudeDecision> = Fact::Input(Input {
        turn: turn.to_owned(),
        kind: InputKind::Prompt,
        value: raw(prompt)?,
        metadata: raw(&serde_json::Value::Null)?,
        hand: None,
        first: None,
        session_id: None,
        item_id: None,
    });
    seq += 1;
    fold.apply(seq, input.seen())?;
    let messages =
        crate::prompt::messages(prompt).map_err(|error| FoldError::Encode(error.to_string()))?;
    for mut message in messages {
        let decision = match fold.admits(&message) {
            Some((input, within)) => {
                let input = u32::try_from(input)
                    .map_err(|_| FoldError::Encode("queued inputs outgrow u32".to_owned()))?;
                let after = message.content.split_off(within.end);
                message.content.truncate(within.start);
                if message.content.is_empty() && after.is_empty() {
                    ClaudeDecision::Admitted { input }
                } else {
                    ClaudeDecision::Admit {
                        input,
                        before: message.content,
                        after,
                    }
                }
            }
            None => ClaudeDecision::Message(message),
        };
        if !crate::sim::mutated(crate::sim::Mutation::ResumeUnadmitted) {
            apply_decision(&mut fold, &mut seq, decision)?;
        }
    }
    if fold.resumes_total_tokens_reminder() {
        let reminder = crate::Message::text(
            crate::Role::System,
            format!(
                "<total_tokens>{} tokens left</total_tokens>",
                crate::environment::TOKEN_BUDGET
            ),
        );
        apply_decision(&mut fold, &mut seq, ClaudeDecision::Message(reminder))?;
    }
    fold.resumed_wire()
}

fn template_tools(body: &[u8]) -> Result<Vec<String>, String> {
    let (TemplateDecision::Rendering { request } | TemplateDecision::Template { request }) =
        serde_json::from_slice(body)
            .map_err(|error| format!("the live template does not decode: {error}"))?;
    Ok(request.tools.into_iter().map(|tool| tool.name).collect())
}

pub async fn resumed(
    store: Arc<dyn GateStore>,
    session: Session,
    policy: Policy,
    workspace: Option<Arc<dyn Workspace>>,
    tools: &dyn Tools,
    names: Vec<String>,
    turn: &str,
    prompt: &Prompt,
) -> Result<Resumed, String> {
    let gates = GateSession::read(Arc::clone(&store), session, policy)
        .await
        .map_err(dbg_err)?
        .with_workspace(workspace);
    rendered(store, gates, tools, names, turn, prompt)
        .await
        .map(|(resumed, _)| resumed)
}

pub async fn recovered(
    store: Arc<dyn GateStore>,
    session: Session,
    policy: Policy,
    workspace: Option<Arc<dyn Workspace>>,
    tools: &dyn Tools,
    names: Vec<String>,
    turn: &str,
    prompt: &Prompt,
) -> Result<(Resumed, Option<Resumable>), String> {
    let gates = GateSession::read(store, session, policy)
        .await
        .map_err(dbg_err)?
        .with_workspace(workspace);
    recovered_session(gates, tools, names, turn, prompt).await
}

pub async fn recovered_session(
    mut gates: GateSession,
    tools: &dyn Tools,
    names: Vec<String>,
    turn: &str,
    prompt: &Prompt,
) -> Result<(Resumed, Option<Resumable>), String> {
    gates.prefetch().await.map_err(dbg_err)?;
    let store = Arc::clone(gates.store());
    let (resumed, gates) = rendered(store, gates, tools, names, turn, prompt).await?;
    let resumable = matches!(resumed, Resumed::Rendered { .. }).then(|| gates.into_resumable());
    Ok((resumed, resumable))
}

async fn rendered(
    store: Arc<dyn GateStore>,
    mut gates: GateSession,
    tools: &dyn Tools,
    mut names: Vec<String>,
    turn: &str,
    prompt: &Prompt,
) -> Result<(Resumed, GateSession), String> {
    let session_id = gates.session().id().to_owned();
    let live = gates.live().map_err(dbg_err)?;
    let pending = live.seen(&prompt_id(turn));
    let Some(digest) = live.template() else {
        return Ok((
            Resumed::Declined("the live context holds no template"),
            gates,
        ));
    };
    let body = match gates.prefetched_template(&digest) {
        Some(body) => body.to_vec(),
        None => store
            .template(&digest)
            .await
            .map_err(|error| error.to_string())?
            .ok_or("the live template is missing")?,
    };
    for name in template_tools(&body)? {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let extract = ClaudeExtract::new(names);
    gates.tool_table(&extract).map_err(dbg_err)?;
    let Some(facts) = gates.read_facts(&extract, tools).await.map_err(dbg_err)? else {
        return Ok((
            Resumed::Declined("the live context holds open effects"),
            gates,
        ));
    };
    let wire = if pending {
        pending_wire(facts)
    } else {
        resumed_wire(facts, turn, prompt)
    }
    .map_err(|error| error.to_string())?;
    let Some(wire) = wire else {
        let reason = if pending {
            "the turn is not suspended at a model request"
        } else {
            "the session is inside a turn"
        };
        return Ok((Resumed::Declined(reason), gates));
    };
    let headers = wire_headers(&wire, &session_id)?;
    Ok((
        Resumed::Rendered {
            body: wire.body().to_owned(),
            headers,
        },
        gates,
    ))
}
