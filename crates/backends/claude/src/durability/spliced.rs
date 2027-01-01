use std::{ops::Range, sync::Arc};

use nanocode_agent_core::input::{Prompt, PromptInput};
use nanocode_gatelog::{Block, Content, Entry, GateStore, InputClass, Outcome, Session, ValueKind};
use nanocode_gates::{GateSession, Policy, prompt_id, unframed_slices};

use super::{
    Resumed,
    common::{dbg_err, wire_headers},
};
use crate::{PreparedWire, SplicedWire, SubscriptionIdentity, ToolResultContent};

const SHAPE: &str = "the spliced renderer does not render this session";
const REQUEST_FIELDS: [&str; 11] = [
    "model",
    "max_tokens",
    "cache_control",
    "output_config",
    "tool_choice",
    "thinking",
    "context_management",
    "system",
    "messages",
    "tools",
    "effort_updates",
];
const TOOL_FIELDS: [&str; 4] = ["name", "description", "input_schema", "strict"];
const IGNORED_DECISIONS: [&str; 3] = ["course", "tasks", "code_calls"];
const CACHE_BREAKPOINTS: usize = 4;

type Fields<'a> = Vec<(&'a [u8], Range<usize>)>;

fn valid_cache_control(bytes: &[u8]) -> bool {
    matches!(
        bytes,
        br#"{"type":"ephemeral"}"#
            | br#"{"type":"ephemeral","ttl":"5m"}"#
            | br#"{"type":"ephemeral","ttl":"1h"}"#
    )
}

fn end(bytes: &[u8], at: usize) -> Option<usize> {
    match *bytes.get(at)? {
        b'"' => {
            let mut index = at + 1;
            loop {
                index += memchr::memchr2(b'"', b'\\', bytes.get(index..)?)?;
                if bytes[index] == b'"' {
                    return Some(index + 1);
                }
                index += 2;
            }
        }
        open @ (b'{' | b'[') => {
            let close = if open == b'{' { b'}' } else { b']' };
            let (mut depth, mut index) = (0_usize, at);
            loop {
                index += memchr::memchr3(b'"', open, close, bytes.get(index..)?)?;
                match bytes[index] {
                    b'"' => {
                        index = end(bytes, index)?;
                        continue;
                    }
                    byte if byte == open => depth += 1,
                    _ => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(index + 1);
                        }
                    }
                }
                index += 1;
            }
        }
        _ => {
            let mut index = at;
            while bytes
                .get(index)
                .is_some_and(|b| b.is_ascii_alphanumeric() || b"+-.".contains(b))
            {
                index += 1;
            }
            (index > at).then_some(index)
        }
    }
}

fn fields(bytes: &[u8], range: Range<usize>) -> Option<Fields<'_>> {
    if bytes.get(range.start) != Some(&b'{') {
        return None;
    }
    let mut out = Vec::new();
    let mut at = range.start + 1;
    if bytes.get(at) == Some(&b'}') {
        return (at + 1 == range.end).then_some(out);
    }
    loop {
        if bytes.get(at) != Some(&b'"') {
            return None;
        }
        let key = end(bytes, at)?;
        let name = &bytes[at + 1..key - 1];
        if name.contains(&b'\\') || bytes.get(key) != Some(&b':') {
            return None;
        }
        let value = end(bytes, key + 1)?;
        out.push((name, key + 1..value));
        match bytes.get(value)? {
            b',' => at = value + 1,
            b'}' => return (value + 1 == range.end).then_some(out),
            _ => return None,
        }
    }
}

fn elements(bytes: &[u8], range: Range<usize>) -> Option<Vec<Range<usize>>> {
    if bytes.get(range.start) != Some(&b'[') {
        return None;
    }
    let mut out = Vec::new();
    let mut at = range.start + 1;
    if bytes.get(at) == Some(&b']') {
        return (at + 1 == range.end).then_some(out);
    }
    loop {
        let value = end(bytes, at)?;
        out.push(at..value);
        match bytes.get(value)? {
            b',' => at = value + 1,
            b']' => return (value + 1 == range.end).then_some(out),
            _ => return None,
        }
    }
}

fn field(fields: &Fields<'_>, name: &str) -> Option<Range<usize>> {
    fields
        .iter()
        .find(|(k, _)| *k == name.as_bytes())
        .map(|(_, v)| v.clone())
}

fn present(bytes: &[u8], fields: &Fields<'_>, name: &str) -> bool {
    field(fields, name).is_some_and(|v| &bytes[v] != b"null")
}

fn text(bytes: &[u8], range: Range<usize>) -> Option<String> {
    (bytes.get(range.start) == Some(&b'"'))
        .then(|| serde_json::from_slice::<String>(&bytes[range]).ok())
        .flatten()
}

fn parse_num<T: std::str::FromStr>(bytes: &[u8], range: Range<usize>) -> Option<T> {
    std::str::from_utf8(&bytes[range]).ok()?.parse().ok()
}

fn quoted(out: &mut Vec<u8>, text: &str) -> Option<()> {
    serde_json::to_writer(&mut *out, text).ok()
}

fn first_message_compacted(messages: &[u8]) -> bool {
    end(messages, 0).is_some_and(|first| {
        memchr::memmem::find(&messages[..first], br#""type":"compaction""#).is_some()
    })
}

struct Template<'a> {
    agent: bool,
    cache_control: Option<&'a [u8]>,
    context_management: bool,
    effort_updates: bool,
    head: &'a [u8],
    model: Range<usize>,
    raw_tools: Option<&'a [u8]>,
    thinking_kept: bool,
    install: Option<String>,
    account: Option<String>,
    profile_session: String,
    structured_outputs: bool,
    system: Option<&'a [u8]>,
    system_markers: usize,
    thinking: bool,
    thinking_binding: bool,
    thinking_updates: bool,
    tool_names: Vec<String>,
    tool_result_tokens: u64,
    tools: Option<Vec<u8>>,
    total_tokens_reminder: bool,
}

fn template(body: &[u8]) -> Option<Template<'_>> {
    let top = fields(body, 0..body.len())?;
    let [(b"rendering", rendering)] = top.as_slice() else {
        return None;
    };
    let rendering = fields(body, rendering.clone())?;
    let request_range = field(&rendering, "request")?;
    let request = fields(body, request_range.clone())?;
    if request
        .iter()
        .any(|(k, _)| !REQUEST_FIELDS.iter().any(|known| known.as_bytes() == *k))
        || &body[field(&request, "messages")?] != b"[]"
    {
        return None;
    }
    let automatic = field(&request, "cache_control")
        .map(|c| &body[c])
        .filter(|c| *c != b"null");
    if automatic.is_some_and(|c| !valid_cache_control(c)) {
        return None;
    }
    let after = if field(&request, "system").is_some() {
        "system"
    } else {
        "messages"
    };
    let at = request
        .iter()
        .find(|(k, _)| *k == after.as_bytes())
        .map(|(k, _)| k.as_ptr() as usize - body.as_ptr() as usize)?;
    let head = &body[request_range.start..at.checked_sub(2)?];
    let system = field(&request, "system").map(|s| &body[s]);
    let mut markers = 0;
    if let Some(system) = system {
        for block in elements(system, 0..system.len())? {
            let block = fields(system, block)?;
            if let Some(control) = field(&block, "cache_control") {
                if !valid_cache_control(&system[control]) {
                    return None;
                }
                markers += 1;
            }
        }
        if automatic.is_some() && markers == 0 {
            return None;
        }
    }
    let mut tool_names = Vec::new();
    let raw_tools = field(&request, "tools").map(|r| &body[r]);
    let tools = match field(&request, "tools") {
        None => None,
        Some(range) => {
            let raw = &body[range.clone()];
            let list = elements(body, range.clone())?;
            for item in &list {
                let tool = fields(body, item.clone())?;
                if tool
                    .iter()
                    .any(|(k, _)| !TOOL_FIELDS.iter().any(|known| known.as_bytes() == *k))
                {
                    return None;
                }
                tool_names.push(text(body, field(&tool, "name")?)?);
            }
            match (automatic, list.last()) {
                (Some(control), Some(last)) => {
                    if markers + 2 > CACHE_BREAKPOINTS {
                        return None;
                    }
                    let close = last.end - range.start - 1;
                    let mut out = Vec::with_capacity(raw.len() + control.len() + 17);
                    out.extend_from_slice(&raw[..close]);
                    out.extend_from_slice(b",\"cache_control\":");
                    out.extend_from_slice(control);
                    out.extend_from_slice(&raw[close..]);
                    Some(out)
                }
                _ => Some(raw.to_vec()),
            }
        }
    };
    let opt_obj = |name| -> Option<Option<Fields<'_>>> {
        match field(&request, name).filter(|r| &body[r.clone()] != b"null") {
            Some(r) => Some(Some(fields(body, r)?)),
            None => Some(None),
        }
    };
    let thinking = opt_obj("thinking")?;
    let output = opt_obj("output_config")?;
    let effort_updates = match field(&request, "effort_updates").map(|v| &body[v]) {
        None | Some(b"false") => false,
        Some(b"true") => true,
        Some(_) => return None,
    };
    let policy = fields(body, field(&rendering, "policy")?)?;
    if field(&policy, "clears").is_some_and(|v| &body[v] != b"false") {
        return None;
    }
    let omit_custom = match &body[field(&policy, "omit_custom_model_thinking")?] {
        b"true" => true,
        b"false" => false,
        _ => return None,
    };
    let thinking_kept = &body[field(&policy, "thinking")?] == b"\"session\"" && !omit_custom;
    let total_tokens_reminder =
        field(&policy, "total_tokens_reminder").is_some_and(|v| &body[v] == b"true");
    let profile = fields(body, field(&rendering, "wire_profile")?)?;
    if &body[field(&profile, "enabled")?] != b"false" {
        return None;
    }
    let identity = fields(body, field(&profile, "identity")?)?;
    let optional_str = |name| -> Option<Option<String>> {
        match field(&identity, name) {
            None => Some(None),
            Some(v) if &body[v.clone()] == b"null" => Some(None),
            Some(v) => text(body, v).map(Some),
        }
    };
    let model = field(&request, "model")?;
    Some(Template {
        agent: !tool_names.is_empty() || thinking.is_some(),
        cache_control: automatic,
        context_management: present(body, &request, "context_management"),
        effort_updates,
        head,
        model: model.start - request_range.start..model.end - request_range.start,
        raw_tools,
        thinking_kept,
        install: optional_str("installId")?,
        account: optional_str("accountUuid")?,
        profile_session: text(body, field(&profile, "session")?)?,
        structured_outputs: output.as_ref().is_some_and(|o| present(body, o, "format")),
        system,
        system_markers: markers,
        thinking: thinking.is_some(),
        thinking_binding: thinking
            .as_ref()
            .is_some_and(|t| field(t, "block_binding").is_some()),
        thinking_updates: thinking
            .as_ref()
            .is_some_and(|t| field(t, "display").is_some_and(|d| &body[d] == b"\"updates\"")),
        tool_names,
        tool_result_tokens: parse_num(body, field(&rendering, "tool_result_tokens")?)?,
        tools,
        total_tokens_reminder,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Speaker {
    User,
    Assistant,
    System,
}

fn wire_order(speakers: &[Speaker]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..speakers.len()).collect();
    for index in (0..order.len().saturating_sub(1)).rev() {
        let mut at = index;
        while at + 1 < order.len()
            && speakers[order[at]] == Speaker::System
            && speakers[order[at + 1]] == Speaker::User
        {
            order.swap(at, at + 1);
            at += 1;
        }
    }
    assert_eq!(
        order.len(),
        speakers.len(),
        "a wire order places every message"
    );
    order
}

fn message(bytes: &[u8], range: Range<usize>, thinking: &mut bool) -> Option<Speaker> {
    let msg = fields(bytes, range)?;
    let [(b"role", role), (b"content", content)] = msg.as_slice() else {
        return None;
    };
    let speaker = match &bytes[role.clone()] {
        b"\"user\"" => Speaker::User,
        b"\"assistant\"" => Speaker::Assistant,
        b"\"system\"" => Speaker::System,
        _ => return None,
    };
    for block in elements(bytes, content.clone())? {
        let block = fields(bytes, block)?;
        match block.as_slice() {
            [(b"type", k), (b"text", v)] if &bytes[k.clone()] == b"\"text\"" => {
                text(bytes, v.clone())?;
            }
            [(b"type", k), (b"id", _), (b"name", _), (b"input", _)]
                if &bytes[k.clone()] == b"\"tool_use\"" => {}
            [(b"type", k), (b"thinking", _), (b"signature", _)]
                if &bytes[k.clone()] == b"\"thinking\"" =>
            {
                *thinking = true;
            }
            [(b"type", k), (b"data", _)] if &bytes[k.clone()] == b"\"redacted_thinking\"" => {
                *thinking = true;
            }
            [
                (b"type", k),
                (b"tool_use_id", _),
                (b"content", v),
                rest @ ..,
            ] if &bytes[k.clone()] == b"\"tool_result\""
                && matches!(rest, [] | [(b"is_error", _)]) =>
            {
                text(bytes, v.clone())?;
            }
            _ => return None,
        }
    }
    Some(speaker)
}

struct Call {
    block: u64,
    id: String,
    name: String,
    result: Option<Vec<u8>>,
}

enum Phase {
    Ready,
    Tools { call: u64, calls: Vec<Call> },
}

struct Queued {
    block: Option<Vec<u8>>,
    turn: String,
}

struct Log<'a> {
    arena: Vec<u8>,
    messages: Vec<Range<usize>>,
    speakers: Vec<Speaker>,
    names: &'a [String],
    open: Option<String>,
    phase: Phase,
    queued: Vec<Queued>,
    route: Option<String>,
    settled: bool,
    summary: Option<Vec<Vec<u8>>>,
    thinking: bool,
    tool_result_tokens: u64,
}

fn write_user_message<'a>(out: &mut Vec<u8>, blocks: impl Iterator<Item = &'a [u8]>) {
    out.extend_from_slice(br#"{"role":"user","content":["#);
    for (index, block) in blocks.enumerate() {
        if index > 0 {
            out.push(b',');
        }
        out.extend_from_slice(block);
    }
    out.extend_from_slice(b"]}");
}

impl Log<'_> {
    fn push_known(&mut self, range: Range<usize>, speaker: Speaker, thinking: bool) {
        self.thinking |= thinking;
        self.messages.push(range);
        self.speakers.push(speaker);
    }

    fn push(&mut self, msg: &[u8]) -> Option<()> {
        let speaker = message(msg, 0..msg.len(), &mut self.thinking)?;
        let start = self.arena.len();
        self.arena.extend_from_slice(msg);
        self.push_known(start..self.arena.len(), speaker, false);
        assert_eq!(
            self.messages.len(),
            self.speakers.len(),
            "every message has its speaker"
        );
        Some(())
    }

    fn prompt(&mut self, turn: String, value: &[u8]) -> Option<()> {
        let prompt = fields(value, 0..value.len())?;
        if prompt
            .iter()
            .any(|(k, _)| !matches!(*k, b"instruction" | b"instruction_revision"))
        {
            return None;
        }
        let range = field(&prompt, "instruction")?;
        let block = (value.get(range.start) == Some(&b'"')).then(|| {
            let raw = &value[range];
            let mut out = Vec::with_capacity(raw.len() + 24);
            out.extend_from_slice(br#"{"type":"text","text":"#);
            out.extend_from_slice(raw);
            out.push(b'}');
            out
        });
        self.open = Some(turn.clone());
        self.queued.push(Queued { block, turn });
        Some(())
    }

    fn harness(&mut self, value: &[u8]) -> Option<()> {
        let decision = fields(value, 0..value.len())?;
        let [(tag, inner)] = decision.as_slice() else {
            return None;
        };
        let ready = matches!(self.phase, Phase::Ready);
        match *tag {
            b"message" if ready => self.push(&value[inner.clone()])?,
            b"admitted" if ready => {
                let admitted = fields(value, inner.clone())?;
                let [(b"input", input)] = admitted.as_slice() else {
                    return None;
                };
                let idx: usize = parse_num(value, input.clone())?;
                if idx >= self.queued.len() {
                    return None;
                }
                let block = self.queued.remove(idx).block?;
                let start = self.arena.len();
                write_user_message(&mut self.arena, std::iter::once(block.as_slice()));
                self.push_known(start..self.arena.len(), Speaker::User, false);
            }
            b"admit" if ready => {
                let admit = fields(value, inner.clone())?;
                let [(b"input", input), (b"before", before), (b"after", after)] = admit.as_slice()
                else {
                    return None;
                };
                let idx: usize = parse_num(value, input.clone())?;
                if idx >= self.queued.len() {
                    return None;
                }
                let before = elements(value, before.clone())?;
                let after = elements(value, after.clone())?;
                let block = self.queued.remove(idx).block?;
                let mut msg = Vec::new();
                write_user_message(
                    &mut msg,
                    before
                        .into_iter()
                        .map(|r| &value[r])
                        .chain(std::iter::once(block.as_slice()))
                        .chain(after.into_iter().map(|r| &value[r])),
                );
                self.push(&msg)?;
            }
            b"splice" if ready && self.queued.is_empty() => {
                let splice = fields(value, inner.clone())?;
                if splice
                    .iter()
                    .any(|(k, _)| !matches!(*k, b"from" | b"to" | b"messages"))
                {
                    return None;
                }
                let from: usize = parse_num(value, field(&splice, "from")?)?;
                let to: usize = parse_num(value, field(&splice, "to")?)?;
                if from > to || to > self.messages.len() {
                    return None;
                }
                let msgs = elements(value, field(&splice, "messages")?)?;
                let tail = self.messages.split_off(to);
                let speakers = self.speakers.split_off(to);
                self.messages.truncate(from);
                self.speakers.truncate(from);
                for range in msgs {
                    self.push(&value[range])?;
                }
                self.messages.extend(tail);
                self.speakers.extend(speakers);
            }
            b"carried" => {
                if present(value, &fields(value, inner.clone())?, "container") {
                    return None;
                }
            }
            tag if IGNORED_DECISIONS.iter().any(|k| k.as_bytes() == tag)
                && !crate::sim::mutated(crate::sim::Mutation::SplicedHarnessDeclined) => {}
            _ => return None,
        }
        Some(())
    }

    fn summary(&mut self, bytes: &[u8]) -> Option<()> {
        let pair = elements(bytes, 0..bytes.len())?;
        let [decision, response] = pair.as_slice() else {
            return None;
        };
        let response = fields(bytes, response.clone())?;
        let decision = fields(bytes, decision.clone())?;
        let [(b"compacted", compacted)] = decision.as_slice() else {
            return None;
        };
        let compacted = fields(bytes, compacted.clone())?;
        if present(bytes, &compacted, "container") || present(bytes, &response, "container") {
            return None;
        }
        self.summary = Some(
            elements(bytes, field(&compacted, "messages")?)?
                .into_iter()
                .map(|r| bytes[r].to_vec())
                .collect(),
        );
        Some(())
    }

    fn summarize(&mut self) -> Option<()> {
        let Some(messages) = self.summary.take() else {
            return Some(());
        };
        if !matches!(self.phase, Phase::Ready) {
            return None;
        }
        self.messages.clear();
        self.speakers.clear();
        for msg in messages {
            self.push(&msg)?;
        }
        Some(())
    }

    fn output(&mut self, call: u64, blocks: &[Block]) -> Option<()> {
        if !matches!(self.phase, Phase::Ready) {
            return None;
        }
        let (Block::Native(envelope), content) = blocks.split_first()? else {
            return None;
        };
        let env = fields(envelope, 0..envelope.len())?;
        if field(&env, "role").map(|r| &envelope[r]) != Some(&b"\"assistant\""[..])
            || present(envelope, &env, "container")
            || content.is_empty()
        {
            return None;
        }
        let start = self.arena.len();
        self.arena
            .extend_from_slice(br#"{"role":"assistant","content":["#);
        let mut calls = Vec::new();
        let mut has_thinking = false;
        for (index, block) in content.iter().enumerate() {
            if index > 0 {
                self.arena.push(b',');
            }
            match block {
                Block::Text(text) => {
                    self.arena.extend_from_slice(br#"{"type":"text","text":"#);
                    quoted(&mut self.arena, text)?;
                }
                Block::ToolUse { id, tool, input } => {
                    let name = self.names.get(usize::try_from(*tool).ok()?)?;
                    self.arena.extend_from_slice(br#"{"type":"tool_use","id":"#);
                    quoted(&mut self.arena, id)?;
                    self.arena.extend_from_slice(br#","name":"#);
                    quoted(&mut self.arena, name)?;
                    self.arena.extend_from_slice(br#","input":"#);
                    self.arena.extend_from_slice(input);
                    calls.push(Call {
                        block: index as u64 + 1,
                        id: id.clone(),
                        name: name.clone(),
                        result: None,
                    });
                }
                Block::Thinking { text, signature } => {
                    has_thinking = true;
                    self.arena
                        .extend_from_slice(br#"{"type":"thinking","thinking":"#);
                    quoted(&mut self.arena, text)?;
                    self.arena.extend_from_slice(br#","signature":"#);
                    quoted(&mut self.arena, &String::from_utf8_lossy(signature))?;
                }
                Block::Redacted(data) => {
                    has_thinking = true;
                    self.arena
                        .extend_from_slice(br#"{"type":"redacted_thinking","data":"#);
                    quoted(&mut self.arena, &String::from_utf8_lossy(data))?;
                }
                Block::Native(_) | Block::Retrieve(_) => return None,
            }
            self.arena.push(b'}');
        }
        self.arena.extend_from_slice(b"]}");
        self.push_known(start..self.arena.len(), Speaker::Assistant, has_thinking);
        if !calls.is_empty() {
            self.phase = Phase::Tools { call, calls };
        }
        Some(())
    }

    fn result(&mut self, call: u64, block: u64, bytes: &[u8]) -> Option<()> {
        let Phase::Tools { call: open, calls } = &mut self.phase else {
            return None;
        };
        if *open != call {
            return None;
        }
        let target = calls.iter_mut().find(|c| c.block == block)?;
        if target.result.is_some() {
            return None;
        }
        let wire = fields(bytes, 0..bytes.len())?;
        if wire.iter().any(|(k, _)| {
            !matches!(
                *k,
                b"output" | b"success" | b"structured_result" | b"metadata" | b"process_trace"
            )
        }) {
            return None;
        }
        let output_range = field(&wire, "output")?;
        if bytes.get(output_range.start) != Some(&b'"') {
            return None;
        }
        let error = match &bytes[field(&wire, "success")?] {
            b"true" => false,
            b"false" => true,
            _ => return None,
        };
        let limit = match target.name.as_str() {
            "Read" => None,
            "exec" | "wait" => Some(self.tool_result_tokens),
            _ => Some(crate::agent::DIRECT_TOOL_RESULT_TOKEN_LIMIT),
        };
        let raw_output = &bytes[output_range.clone()];
        let fits_raw = limit
            .is_none_or(|l| (raw_output.len().saturating_sub(2) as u64) <= l.saturating_mul(4));
        let mut out = Vec::with_capacity(raw_output.len() + target.id.len() + 64);
        out.extend_from_slice(br#"{"type":"tool_result","tool_use_id":"#);
        quoted(&mut out, &target.id)?;
        out.extend_from_slice(br#","content":"#);
        if fits_raw {
            out.extend_from_slice(raw_output);
        } else {
            let output = text(bytes, output_range)?;
            let content = match limit {
                None => output,
                Some(l) => {
                    match crate::agent::bound_tool_result(ToolResultContent::Text(output), l).0 {
                        ToolResultContent::Text(t) => t,
                        ToolResultContent::Blocks(_) => return None,
                    }
                }
            };
            quoted(&mut out, &content)?;
        }
        if error || target.name == "Bash" {
            out.extend_from_slice(if error {
                br#","is_error":true"#
            } else {
                br#","is_error":false"#
            });
        }
        out.push(b'}');
        target.result = Some(out);
        if calls.iter().any(|c| c.result.is_none()) {
            return Some(());
        }
        let Phase::Tools { calls, .. } = std::mem::replace(&mut self.phase, Phase::Ready) else {
            return None;
        };
        let start = self.arena.len();
        write_user_message(
            &mut self.arena,
            calls.iter().map(|c| c.result.as_deref().unwrap_or(&[])),
        );
        self.push_known(start..self.arena.len(), Speaker::User, false);
        Some(())
    }
}

async fn walk(gates: &GateSession, log: &mut Log<'_>) -> Result<Option<()>, String> {
    for live in gates.live().map_err(dbg_err)?.iter() {
        let entry = &live.entry;
        if log.summary.is_some() {
            match entry {
                Entry::Seen(_) => {
                    if log.summarize().is_none() {
                        return Ok(None);
                    }
                    continue;
                }
                Entry::Value { .. } | Entry::Close(_) => {}
                Entry::Input { class, .. } if !matches!(class, InputClass::Harness) => {}
                _ => continue,
            }
        }
        if matches!(
            entry,
            Entry::Input { .. } | Entry::Output { .. } | Entry::Result { .. }
        ) {
            log.settled = false;
        }
        let applied = match entry {
            Entry::Template(_) => {
                log.route = None;
                Some(())
            }
            Entry::Input { class, content, .. } => {
                if matches!(content, Content::Workspace { .. }) {
                    return Ok(None);
                }
                let bytes = gates.bytes(content).await.map_err(dbg_err)?;
                let (turn, value) = unframed_slices(*class, &bytes)?;
                match class {
                    InputClass::Prompt => log.prompt(turn.to_owned(), value),
                    InputClass::Harness => log.harness(value),
                    _ => None,
                }
            }
            Entry::Output { call, blocks } => log.output(*call, blocks),
            Entry::Result {
                call,
                block,
                content,
                ..
            } => {
                if matches!(content, Content::Workspace { .. }) {
                    return Ok(None);
                }
                let bytes = gates.bytes(content).await.map_err(dbg_err)?;
                log.result(*call, *block, &bytes)
            }
            Entry::Value { what, bytes } => match what {
                ValueKind::Route => String::from_utf8(bytes.clone())
                    .ok()
                    .map(|m| log.route = Some(m)),
                ValueKind::Time
                | ValueKind::Id
                | ValueKind::ContextNotice
                | ValueKind::TurnCost => Some(()),
            },
            Entry::Summary(content) => log.summary(&gates.bytes(content).await.map_err(dbg_err)?),
            Entry::Seen(_) | Entry::Tools(_) => Some(()),
            Entry::Close(outcome) => (!matches!(outcome, Outcome::Interrupted)).then(|| {
                if let Some(turn) = log.open.take() {
                    log.queued.retain(|q| q.turn != turn);
                }
                log.settled = true;
            }),
        };
        if applied.is_none() {
            return Ok(None);
        }
    }
    Ok(log.summarize())
}

pub async fn spliced_session(
    gates: GateSession,
    names: Vec<String>,
    turn: &str,
    prompt: &Prompt,
) -> Result<Resumed, String> {
    spliced_inner(gates, names, turn, prompt)
        .await
        .map(|(r, _)| r)
}

pub async fn spliced_resumable(
    gates: GateSession,
    names: Vec<String>,
    turn: &str,
    prompt: &Prompt,
) -> Result<(Resumed, GateSession), String> {
    spliced_inner(gates, names, turn, prompt).await
}

pub async fn spliced(
    store: Arc<dyn GateStore>,
    session: Session,
    policy: Policy,
    names: Vec<String>,
    turn: &str,
    prompt: &Prompt,
) -> Result<Resumed, String> {
    let gates = GateSession::read(store, session, policy)
        .await
        .map_err(dbg_err)?;
    spliced_session(gates, names, turn, prompt).await
}

async fn spliced_inner(
    mut gates: GateSession,
    mut names: Vec<String>,
    turn: &str,
    prompt: &Prompt,
) -> Result<(Resumed, GateSession), String> {
    let session_id = gates.session().id().to_owned();
    let store = Arc::clone(gates.store());
    let live = gates.live().map_err(dbg_err)?;
    if live.seen(&prompt_id(turn)) {
        return Ok((
            Resumed::Declined("the log already holds this prompt"),
            gates,
        ));
    }
    let Some(digest) = live.template() else {
        return Ok((
            Resumed::Declined("the live context holds no template"),
            gates,
        ));
    };
    if !gates.unresolved().map_err(dbg_err)?.is_empty() {
        return Ok((
            Resumed::Declined("the live context holds open effects"),
            gates,
        ));
    }
    let PromptInput::Text(instruction) = &prompt.instruction else {
        return Ok((Resumed::Declined(SHAPE), gates));
    };
    if !prompt.transcript().is_empty() {
        return Ok((Resumed::Declined(SHAPE), gates));
    }
    let body = store
        .template(&digest)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("the live template is missing")?;
    let Some(template) = template(&body) else {
        return Ok((Resumed::Declined(SHAPE), gates));
    };
    for name in &template.tool_names {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }
    if let Some(rendered) = try_fast_spliced(&gates, digest, &template, instruction, &session_id)? {
        return Ok((rendered, gates));
    }
    gates
        .tool_table(&crate::durability::ClaudeExtract::new(names.clone()))
        .map_err(dbg_err)?;
    let entries = gates.live().map_err(dbg_err)?.len();
    let mut log = Log {
        arena: Vec::with_capacity(entries.saturating_mul(256)),
        messages: Vec::with_capacity(entries / 2 + 4),
        speakers: Vec::with_capacity(entries / 2 + 4),
        names: &names,
        open: None,
        phase: Phase::Ready,
        queued: Vec::new(),
        route: None,
        settled: true,
        summary: None,
        thinking: false,
        tool_result_tokens: template.tool_result_tokens,
    };
    if walk(&gates, &mut log).await?.is_none()
        || log.open.is_some()
        || !log.settled
        || !log.queued.is_empty()
        || !matches!(log.phase, Phase::Ready)
        || log.messages.is_empty()
        || (log.thinking && !template.thinking_kept)
    {
        return Ok((Resumed::Declined(SHAPE), gates));
    }
    let resumed = finish_walked_spliced(&template, &mut log, instruction, &session_id)?;
    Ok((resumed, gates))
}

#[inline(never)]
fn finalize_spliced_wire(
    template: &Template<'_>,
    out: Vec<u8>,
    compaction: bool,
    mid_conversation_system: bool,
    session_id: &str,
) -> Result<Resumed, String> {
    let body = String::from_utf8(out).map_err(|e| e.to_string())?;
    let wire = PreparedWire::spliced(
        String::new(),
        SplicedWire {
            agent: template.agent,
            compaction,
            context_management: template.context_management,
            effort_updates: template.effort_updates,
            mid_conversation_system,
            structured_outputs: template.structured_outputs,
            thinking: template.thinking,
            thinking_binding: template.thinking_binding,
            thinking_updates: template.thinking_updates,
        },
    );
    Ok(Resumed::Rendered {
        body,
        headers: wire_headers(&wire, session_id)?,
    })
}

#[inline(never)]
fn write_spliced_head(
    out: &mut Vec<u8>,
    template: &Template<'_>,
    route: Option<&str>,
) -> Result<(), String> {
    match route {
        None => out.extend_from_slice(template.head),
        Some(model) => {
            out.extend_from_slice(&template.head[..template.model.start]);
            quoted(out, model).ok_or("the routed model does not encode")?;
            out.extend_from_slice(&template.head[template.model.end..]);
        }
    }
    if let Some(system) = template.system {
        out.extend_from_slice(b",\"system\":");
        out.extend_from_slice(system);
    }
    Ok(())
}

#[inline(never)]
fn write_spliced_tail(
    out: &mut Vec<u8>,
    tools: Option<&[u8]>,
    user_id: &str,
) -> Result<(), String> {
    out.extend_from_slice(b"],");
    if let Some(tools) = tools {
        out.extend_from_slice(b"\"tools\":");
        out.extend_from_slice(tools);
        out.push(b',');
    }
    out.extend_from_slice(b"\"metadata\":{\"user_id\":");
    quoted(out, user_id).ok_or("the metadata does not encode")?;
    out.extend_from_slice(b"},\"stream\":true}");
    Ok(())
}

#[inline(never)]
fn spliced_user_id(template: &Template<'_>) -> Result<String, String> {
    SubscriptionIdentity {
        install_id: template.install.clone(),
        account_uuid: template.account.clone(),
        ..SubscriptionIdentity::default()
    }
    .api_user_id(&template.profile_session)
    .map_err(|e| e.to_string())
}

fn total_tokens_enabled(template: &Template<'_>, route: Option<&str>) -> bool {
    template.total_tokens_reminder
        && route.is_none_or(|model| crate::environment::total_tokens_reminder(model, true))
}

fn write_user_prompt(out: &mut Vec<u8>, instruction: &str) -> Result<(), String> {
    out.extend_from_slice(br#"{"role":"user","content":[{"type":"text","text":"#);
    quoted(out, instruction).ok_or("the prompt does not encode")?;
    out.extend_from_slice(b"}]}");
    Ok(())
}

fn write_total_tokens_note(out: &mut Vec<u8>) {
    out.extend_from_slice(
        format!(
            r#"{{"role":"system","content":[{{"type":"text","text":"<total_tokens>{} tokens left</total_tokens>"}}]}}"#,
            crate::environment::TOKEN_BUDGET
        )
        .as_bytes(),
    );
}

#[inline(never)]
fn try_fast_spliced(
    gates: &GateSession,
    digest: nanocode_gatelog::Hash,
    template: &Template<'_>,
    instruction: &str,
    session_id: &str,
) -> Result<Option<Resumed>, String> {
    if crate::sim::mutated(crate::sim::Mutation::SplicedPromptDropped) {
        return Ok(None);
    }
    let Some((snapshot, route_bytes)) = gates.held_exact_fold(
        <crate::durability::ClaudeFold as nanocode_durability_core::DurableFold>::FAMILY,
        <crate::durability::ClaudeFold as nanocode_durability_core::DurableFold>::FORMAT,
        digest,
    ) else {
        return Ok(None);
    };
    let mut rendered = Vec::new();
    let direct = crate::durability::ClaudeFold::render_spliced_snapshot(
        &snapshot,
        template.thinking_kept,
        &mut rendered,
    );
    let Some(has_system) = direct.or_else(|| {
        nanocode_durability_core::Folded::<crate::durability::ClaudeFold>::open(
            Some(snapshot),
            Vec::new(),
            |_| {
                Err(nanocode_durability_core::FoldError::Decode {
                    seq: 0,
                    reason: String::new(),
                })
            },
        )
        .ok()
        .and_then(|(folded, _)| {
            rendered.clear();
            folded
                .state()
                .render_spliced(template.thinking_kept, &mut rendered)
        })
    }) else {
        return Ok(None);
    };
    let route = route_bytes
        .as_deref()
        .and_then(|b| std::str::from_utf8(b).ok());
    let total_tokens = total_tokens_enabled(template, route);
    let user_id = spliced_user_id(template)?;
    let size = template.head.len()
        + template.system.map_or(0, <[u8]>::len)
        + template.tools.as_ref().map_or(0, Vec::len)
        + rendered.len()
        + instruction.len()
        + user_id.len()
        + 384;
    let mut out = Vec::with_capacity(size);
    write_spliced_head(&mut out, template, route)?;
    out.extend_from_slice(b",\"messages\":[");
    out.extend_from_slice(&rendered);
    out.push(b',');
    write_user_prompt(&mut out, instruction)?;
    if total_tokens {
        out.push(b',');
        write_total_tokens_note(&mut out);
    }
    write_spliced_tail(&mut out, template.tools.as_deref(), &user_id)?;
    finalize_spliced_wire(
        template,
        out,
        first_message_compacted(&rendered),
        has_system || total_tokens,
        session_id,
    )
    .map(Some)
}

#[inline(never)]
fn finish_walked_spliced(
    template: &Template<'_>,
    log: &mut Log<'_>,
    instruction: &str,
    session_id: &str,
) -> Result<Resumed, String> {
    let tools_bytes =
        if template.cache_control.is_some() && template.system_markers + 2 > CACHE_BREAKPOINTS {
            template.raw_tools
        } else {
            template.tools.as_deref()
        };
    let user_id = spliced_user_id(template)?;
    let size = template.head.len()
        + template.system.map_or(0, <[u8]>::len)
        + tools_bytes.map_or(0, <[u8]>::len)
        + log.messages.iter().map(|m| m.len() + 1).sum::<usize>()
        + instruction.len()
        + user_id.len()
        + 256;
    let mut out = Vec::with_capacity(size);
    write_spliced_head(&mut out, template, log.route.as_deref())?;
    let total_tokens = total_tokens_enabled(template, log.route.as_deref());
    if !crate::sim::mutated(crate::sim::Mutation::SplicedPromptDropped) {
        let start = log.arena.len();
        write_user_prompt(&mut log.arena, instruction)?;
        log.push_known(start..log.arena.len(), Speaker::User, false);
        if total_tokens {
            let start = log.arena.len();
            write_total_tokens_note(&mut log.arena);
            log.push_known(start..log.arena.len(), Speaker::System, false);
        }
    }
    out.extend_from_slice(b",\"messages\":[");
    for (index, at) in wire_order(&log.speakers).into_iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        out.extend_from_slice(&log.arena[log.messages[at].clone()]);
    }
    write_spliced_tail(&mut out, tools_bytes, &user_id)?;
    finalize_spliced_wire(
        template,
        out,
        first_message_compacted(&log.arena[log.messages[0].clone()]),
        log.speakers.contains(&Speaker::System),
        session_id,
    )
}
