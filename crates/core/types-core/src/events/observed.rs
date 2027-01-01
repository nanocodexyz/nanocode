use std::collections::{HashMap, HashSet, VecDeque};

use super::{AgentEventData, AgentEventKind, AssistantEvent, ModelEvent, RunEvent, TransportEvent};
use crate::responses::MessagePhase;

#[derive(Clone, Copy, Debug, Default)]
pub struct MessagePhases {
    stop_reasons: bool,
    completion: Option<(u32, Option<MessagePhase>)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Shown {
    pub phase: Option<MessagePhase>,
    pub complete: bool,
}

impl MessagePhases {
    #[must_use]
    pub const fn new(stop_reasons: bool) -> Self {
        Self {
            stop_reasons,
            completion: None,
        }
    }

    pub fn observe(&mut self, event: &AgentEventData) -> Option<Shown> {
        if let AgentEventData::Model(ModelEvent::CallCompleted(call)) = event {
            self.completion = Some((
                call.call_index,
                match call.status.as_str() {
                    "end_turn" if call.tool_calls == 0 => Some(MessagePhase::FinalAnswer),
                    "tool_use" | "pause_turn" => Some(MessagePhase::Commentary),
                    _ => None,
                },
            ));
        }
        let (index, phase, complete) = match event {
            AgentEventData::Assistant(AssistantEvent::Delta(d)) => {
                (d.model_call_index, d.phase, false)
            }
            AgentEventData::Assistant(AssistantEvent::Message(m)) => {
                (m.model_call_index, m.phase, true)
            }
            _ => return None,
        };
        if phase.is_some() {
            return Some(Shown { phase, complete });
        }
        if !self.stop_reasons {
            return None;
        }
        let phase = self
            .completion
            .filter(|(call, _)| complete && *call == index)
            .and_then(|(_, phase)| phase);
        Some(Shown { phase, complete })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Streaming {
    pub speaking: bool,
    pub calling: bool,
}

impl Streaming {
    pub const fn observe(&mut self, event: &AgentEventData) {
        (self.speaking, self.calling) = match event {
            AgentEventData::Assistant(_) => (true, true),
            AgentEventData::Model(ModelEvent::CallStarted(_)) => (false, true),
            AgentEventData::Model(ModelEvent::CallCompleted(_) | ModelEvent::CallFailed(_)) => {
                (false, false)
            }
            _ => return,
        };
    }

    #[must_use]
    pub const fn quiet(self, calls_cut: bool) -> bool {
        !self.speaking && (!self.calling || calls_cut)
    }
}

#[derive(serde::Deserialize)]
struct Retrying {
    model_call_index: Option<u32>,
    #[serde(default)]
    error_class: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ModelRetries {
    retried: HashMap<u32, (&'static str, u32)>,
    exhausted: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Retry<'a> {
    Attempt {
        cause: &'static str,
    },
    Settled {
        model: &'a str,
        cause: &'static str,
        retries: u32,
        recovered: bool,
    },
}

impl ModelRetries {
    #[must_use]
    pub fn cause(class: &str) -> &'static str {
        match class {
            "premature_close"
            | "receive_transport"
            | "send_transport"
            | "handshake_transport"
            | "https_transport"
            | "transport"
            | "incomplete_stream" => "connection",
            "http_timeout" | "https_timeout" | "handshake_timeout" | "send_timeout"
            | "transport_timeout" | "stream_timeout" => "timeout",
            "https_rate_limit"
            | "api_rate_limit"
            | "handshake_rate_limit"
            | "http_rate_limit"
            | "stream_rate_limit" => "rate_limit",
            "api_overload" | "http_overloaded" | "stream_overloaded" => "overloaded",
            "https_server" | "api_server" | "handshake_server" | "api_failed"
            | "api_incomplete" | "http_server" | "stream_api_error" => "server",
            _ => "other",
        }
    }

    pub fn observe<'a>(&mut self, data: &'a AgentEventData) -> Option<Retry<'a>> {
        let (index, model, recovered) = match data {
            AgentEventData::Model(ModelEvent::CallStarted(call)) => {
                if !crate::sim::mutated(crate::sim::Mutation::ModelRetriesKeepsStale) {
                    self.retried.remove(&call.call_index);
                }
                return None;
            }
            AgentEventData::Transport(event)
                if event.kind() == AgentEventKind::ModelAttemptRetrying =>
            {
                let Ok(Retrying {
                    model_call_index: Some(index),
                    error_class,
                }) = event.decode_payload::<Retrying>()
                else {
                    return None;
                };
                let cause = Self::cause(error_class.as_deref().unwrap_or_default());
                let retried = self.retried.entry(index).or_insert((cause, 0));
                *retried = (cause, retried.1 + 1);
                return Some(Retry::Attempt { cause });
            }
            AgentEventData::Model(ModelEvent::CallCompleted(call)) => {
                (call.call_index, call.model.as_str(), true)
            }
            AgentEventData::Model(ModelEvent::CallFailed(call)) => {
                (call.call_index, call.model.as_str(), false)
            }
            _ => return None,
        };
        let (cause, retries) = self.retried.remove(&index)?;
        if !recovered {
            self.exhausted = Some(cause);
        }
        Some(Retry::Settled {
            model,
            cause,
            retries,
            recovered,
        })
    }

    #[must_use]
    pub const fn exhausted(&self) -> Option<&'static str> {
        self.exhausted
    }
}

#[derive(Clone, Debug, Default)]
pub struct AssistantText {
    streaming: HashMap<String, (u32, String)>,
    calls: HashMap<u32, Attempts>,
}

#[derive(Clone, Debug, Default)]
struct Attempts {
    shown: Vec<String>,
    replaced: VecDeque<String>,
    aliases: HashMap<String, String>,
    restarted: HashSet<String>,
}

#[derive(Clone, Debug)]
pub struct AssistantTextUpdate<'a> {
    pub key: String,
    pub text: &'a str,
    pub delta: Option<&'a str>,
    pub complete: bool,
}

impl AssistantText {
    pub fn key(item_id: Option<&str>, model_call_index: u32) -> String {
        item_id.map_or_else(|| format!("model-{model_call_index}"), str::to_owned)
    }

    #[must_use]
    pub fn text(&self, key: &str) -> Option<&str> {
        self.streaming.get(key).map(|(_, text)| text.as_str())
    }

    fn shown(&mut self, item_id: Option<&str>, model_call_index: u32) -> (String, bool) {
        let key = Self::key(item_id, model_call_index);
        let attempts = self.calls.entry(model_call_index).or_default();
        let key = match attempts.aliases.get(&key) {
            Some(shown) => shown.clone(),
            None if attempts.shown.contains(&key) => key,
            None => match attempts.replaced.pop_front() {
                Some(shown) => {
                    if shown != key {
                        attempts.aliases.insert(key, shown.clone());
                    }
                    shown
                }
                None => key,
            },
        };
        if !attempts.shown.contains(&key) {
            attempts.shown.push(key.clone());
        }
        let restarted = attempts.restarted.remove(&key);
        (key, restarted)
    }

    fn retrying(&mut self, event: &TransportEvent) {
        let Some(index) = event
            .decode_payload::<Retrying>()
            .ok()
            .and_then(|r| r.model_call_index)
        else {
            return;
        };
        let Some(attempts) = self.calls.get_mut(&index) else {
            return;
        };
        let mut replaced: VecDeque<String> = std::mem::take(&mut attempts.shown).into();
        replaced.extend(std::mem::take(&mut attempts.replaced));
        for key in &replaced {
            self.streaming.remove(key);
            attempts.restarted.insert(key.clone());
        }
        attempts.replaced = replaced;
    }

    fn clear_call(&mut self, call_index: u32) {
        self.calls.remove(&call_index);
        self.streaming.retain(|_, (owner, _)| *owner != call_index);
    }

    pub fn observe<'a>(&'a mut self, data: &'a AgentEventData) -> Option<AssistantTextUpdate<'a>> {
        match data {
            AgentEventData::Assistant(AssistantEvent::Delta(delta)) => {
                let (key, restarted) = self.shown(delta.item_id.as_deref(), delta.model_call_index);
                let (_, text) = self
                    .streaming
                    .entry(key.clone())
                    .or_insert_with(|| (delta.model_call_index, String::new()));
                text.push_str(&delta.text);
                Some(AssistantTextUpdate {
                    key,
                    text,
                    delta: (!restarted).then_some(delta.text.as_str()),
                    complete: false,
                })
            }
            AgentEventData::Assistant(AssistantEvent::Message(message)) => {
                let (key, _) = self.shown(message.item_id.as_deref(), message.model_call_index);
                self.streaming.remove(&key);
                Some(AssistantTextUpdate {
                    key,
                    text: &message.text,
                    delta: None,
                    complete: true,
                })
            }
            AgentEventData::Transport(event)
                if event.kind() == AgentEventKind::ModelAttemptRetrying =>
            {
                self.retrying(event);
                None
            }
            AgentEventData::Model(ModelEvent::CallStarted(call)) => {
                if !crate::sim::mutated(crate::sim::Mutation::AssistantTextKeepsStale) {
                    self.clear_call(call.call_index);
                }
                None
            }
            AgentEventData::Model(ModelEvent::CallCompleted(call)) => {
                self.calls.remove(&call.call_index);
                None
            }
            AgentEventData::Model(ModelEvent::CallFailed(call)) => {
                if crate::sim::mutated(crate::sim::Mutation::AssistantTextKeepsStale) {
                    self.calls.remove(&call.call_index);
                } else {
                    self.clear_call(call.call_index);
                }
                None
            }
            AgentEventData::Run(RunEvent::Started(_)) => {
                if !crate::sim::mutated(crate::sim::Mutation::AssistantTextIgnoresRunStart) {
                    self.calls.clear();
                    self.streaming.clear();
                }
                None
            }
            _ => None,
        }
    }
}
