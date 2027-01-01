use std::collections::{BTreeMap, HashMap, HashSet};

use nanocode_agent_core::{
    HarnessFamily, SessionCheckpoint,
    session::{ToolOutcome, TranscriptItem},
};
use nanocode_durability::{
    AdmittedTurn, Advanced, Checkpoint, CheckpointFormat, EncodedPayload, Error, FormatFuture,
    Hydrated, PayloadReader, Previous, RenderCheckpoint, Result, SeedFact, Sequence, SessionRecord,
    UnfinishedFacts, UnfinishedTurn, load_sequence, load_sequence_from, load_sequence_payloads,
    sequence_references_from,
};
use serde::Deserialize;
use serde_json::Value;

use super::common::{Prefix, keep_prefix, prefix};

pub struct ClaudeCheckpointFormat;

#[derive(Deserialize)]
struct PagedConversation {
    version: u32,
    messages: Sequence,
    #[serde(default)]
    code_calls: Option<Sequence>,
    #[serde(default)]
    code_calls_skip: usize,
    #[serde(default)]
    code_calls_bytes: Option<u64>,
    #[serde(default)]
    compacted: Option<Sequence>,
    #[serde(default)]
    paged: Option<Sequence>,
    #[serde(default)]
    admitted_base: Option<EncodedPayload>,
    #[serde(default)]
    admitted_tool_ids: Vec<String>,
    #[serde(default)]
    unadmitted_tool_ids: HashSet<String>,
}

#[derive(Deserialize)]
struct AdmittedBase {
    ids: Vec<String>,
}

#[derive(Clone, Default)]
pub(crate) struct HydratedConversation {
    messages: LoadedSequence,
    code_calls: Option<LoadedSequence>,
    code_call_pages: Option<crate::agent::CodeCallPages>,
    compacted: Option<LoadedSequence>,
    compacted_pages: Option<Sequence>,
    admits: Option<HashSet<String>>,
    loaded_bytes: u64,
}

#[derive(Clone, Default)]
struct LoadedSequence {
    references: Vec<EncodedPayload>,
    loaded: Vec<EncodedPayload>,
}

fn decode_payloads(payloads: &[EncodedPayload]) -> Result<Value> {
    payloads
        .iter()
        .map(EncodedPayload::decode::<Value>)
        .collect::<Result<Vec<_>>>()
        .map(Value::Array)
}

fn write_pages(
    conversation: &mut serde_json::Map<String, Value>,
    messages: &[EncodedPayload],
    code_calls: Option<&[EncodedPayload]>,
    compacted: Option<&[EncodedPayload]>,
    compacted_pages: Option<&Sequence>,
    always_write_compacted_pages: bool,
) -> Result<()> {
    conversation.insert("messages".into(), decode_payloads(messages)?);
    if let Some(code_calls) = code_calls {
        conversation.insert("code_calls".into(), decode_payloads(code_calls)?);
    }
    if let Some(compacted) = compacted {
        conversation.insert("compacted".into(), decode_payloads(compacted)?);
    }
    if let Some(pages) =
        compacted_pages.filter(|_| always_write_compacted_pages || compacted.is_none())
    {
        conversation.insert(
            "compacted_pages".into(),
            serde_json::to_value(pages).map_err(Error::InvalidPayload)?,
        );
    }
    Ok(())
}

impl HydratedConversation {
    pub(crate) fn whole(&self, head: &Value) -> Result<Value> {
        assert!(
            self.code_call_pages.is_none(),
            "a rendered conversation holds its code rounds"
        );
        let mut checkpoint = head.clone();
        write_pages(
            object(&mut checkpoint, "/conversation")?,
            &self.messages.loaded,
            self.code_calls.as_ref().map(|s| s.loaded.as_slice()),
            self.compacted.as_ref().map(|s| s.loaded.as_slice()),
            self.compacted_pages.as_ref(),
            false,
        )?;
        Ok(checkpoint)
    }

    pub(crate) const fn loaded_bytes(&self) -> u64 {
        self.loaded_bytes
    }

    pub(super) fn into_pages(self) -> crate::agent::ContinuationPages {
        crate::agent::ContinuationPages {
            messages: self.messages.loaded,
            code_calls: self.code_calls.map(|s| s.loaded),
            code_call_pages: self.code_call_pages,
            compacted: self
                .compacted_pages
                .is_none()
                .then(|| self.compacted.map(|s| s.loaded))
                .flatten(),
            compacted_pages: self.compacted_pages,
            admits: self.admits,
        }
    }
}

#[derive(Clone)]
pub(crate) struct TypedSnapshot {
    pub(crate) head: Value,
    pub(crate) conversation: HydratedConversation,
}

impl RenderCheckpoint for TypedSnapshot {
    fn render(&self) -> Result<Value> {
        self.conversation.whole(&self.head)
    }
}

fn typed_checkpoint(
    head: Value,
    conversation: Option<HydratedConversation>,
) -> (Checkpoint, Option<Hydrated>) {
    match conversation {
        Some(conversation) => {
            let hydrated = Hydrated::rendering(TypedSnapshot {
                head: head.clone(),
                conversation,
            });
            (Checkpoint::typed(head, hydrated.clone()), Some(hydrated))
        }
        None => (Checkpoint::from(head), None),
    }
}

#[derive(Deserialize)]
struct PagedRecord {
    entries: Vec<(usize, Value, serde_json::Map<String, Value>)>,
}

type PagedMessages = BTreeMap<usize, (Value, serde_json::Map<String, Value>)>;

fn json_bytes(payloads: &[EncodedPayload]) -> u64 {
    payloads
        .iter()
        .filter_map(|p| p.json().ok())
        .map(|j| j.len() as u64)
        .sum()
}

async fn paged_messages(
    reader: PayloadReader<'_>,
    sequence: Option<Sequence>,
    read: &mut HashSet<String>,
    reuse: &mut Reuse,
) -> Result<PagedMessages> {
    let Some(sequence) = sequence else {
        return Ok(PagedMessages::new());
    };
    let payloads = load_sequence_payloads(reader, sequence, read).await?;
    reuse.bytes += json_bytes(&payloads);
    let mut paged = PagedMessages::new();
    for payload in &payloads {
        let record: PagedRecord = payload.decode()?;
        paged.extend(record.entries.into_iter().map(|(at, r, m)| (at, (r, m))));
    }
    Ok(paged)
}

fn paged_payload(
    (results, message): &(Value, serde_json::Map<String, Value>),
    original: &EncodedPayload,
) -> Result<EncodedPayload> {
    let mut message = message.clone();
    message.insert("paged".into(), Value::String(original.key().to_owned()));
    message.insert("results".into(), results.clone());
    serde_json::to_string(&message)
        .map(|json| EncodedPayload::from_json(json.into()))
        .map_err(Error::InvalidPayload)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lazy {
    Whole,
    Compacted,
    History,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Messages {
    Loaded,
    Referenced,
}

#[derive(Default)]
struct Reuse {
    reused: usize,
    decoded: usize,
    bytes: u64,
}

async fn advance_sequence(
    reader: PayloadReader<'_>,
    sequence: Sequence,
    skip: usize,
    read: &mut HashSet<String>,
    kept: Option<LoadedSequence>,
    reuse: &mut Reuse,
    (paged, messages): (&PagedMessages, Messages),
) -> Result<LoadedSequence> {
    let references = sequence_references_from(reader, sequence, skip, read).await?;
    let mut loaded = match kept {
        Some(kept) if kept.references.len() == kept.loaded.len() => {
            let reused = kept
                .references
                .iter()
                .zip(&references)
                .take_while(|(k, r)| k.key() == r.key())
                .count();
            let mut loaded = kept.loaded;
            loaded.truncate(reused);
            loaded
        }
        _ => Vec::new(),
    };
    let reused = loaded.len();
    reuse.reused += reused;
    reuse.decoded += references.len() - reused;
    if reused < references.len() {
        let wanted = (reused..references.len())
            .filter(|at| !paged.contains_key(at) && messages == Messages::Loaded)
            .map(|at| references[at].clone())
            .collect::<Vec<_>>();
        let fetched = reader.take_payloads(wanted).await?;
        reuse.bytes += json_bytes(&fetched);
        let mut fetched = fetched.into_iter();
        for (at, reference) in references.iter().enumerate().skip(reused) {
            match (paged.get(&at), messages) {
                (Some(entry), _) => {
                    read.insert(reference.key().to_owned());
                    loaded.push(paged_payload(entry, reference)?);
                }
                (None, Messages::Referenced) => loaded.push(reference.reference()),
                (None, Messages::Loaded) => loaded.push(fetched.next().ok_or_else(|| {
                    Error::InvalidState("loading a sequence lost a payload".into())
                })?),
            }
        }
        assert!(
            fetched.next().is_none(),
            "a sequence load uses every payload it read"
        );
    }
    Ok(LoadedSequence { references, loaded })
}

impl PagedConversation {
    async fn advance(
        self,
        reader: PayloadReader<'_>,
        conversation: &mut serde_json::Map<String, Value>,
        read: &mut HashSet<String>,
        previous: Option<HydratedConversation>,
        reuse: &mut Reuse,
        (lazy, form): (Lazy, Messages),
    ) -> Result<HydratedConversation> {
        let previous = previous.unwrap_or_default();
        let paged = paged_messages(reader, self.paged, read, reuse).await?;
        let messages = advance_sequence(
            reader,
            self.messages,
            0,
            read,
            Some(previous.messages),
            reuse,
            (&paged, form),
        )
        .await?;
        let mut hydrated = HydratedConversation {
            messages,
            ..HydratedConversation::default()
        };
        let empty = PagedMessages::new();
        if let Some(code_calls) = self
            .code_calls
            .filter(|_| !crate::sim::mutated(crate::sim::Mutation::CodeCallsDropped))
        {
            let deferred = (lazy == Lazy::History)
                .then(|| {
                    crate::agent::CodeCallPages::new(
                        &code_calls,
                        self.code_calls_skip,
                        self.code_calls_bytes,
                    )
                })
                .flatten();
            match deferred {
                Some(pages) => hydrated.code_call_pages = Some(pages),
                None => {
                    hydrated.code_calls = Some(
                        advance_sequence(
                            reader,
                            code_calls,
                            self.code_calls_skip,
                            read,
                            previous.code_calls,
                            reuse,
                            (&empty, Messages::Loaded),
                        )
                        .await?,
                    );
                }
            }
        }
        if let Some(compacted) = self.compacted {
            let resumable = compacted.count().is_some();
            if resumable {
                hydrated.compacted_pages = Some(compacted.clone());
            }
            if lazy == Lazy::Whole || !resumable {
                hydrated.compacted = Some(
                    advance_sequence(
                        reader,
                        compacted,
                        0,
                        read,
                        previous.compacted,
                        reuse,
                        (&empty, Messages::Loaded),
                    )
                    .await?,
                );
            }
        }
        if self.version >= 3 {
            let mut admitted = match self.admitted_base {
                Some(base) => {
                    read.insert(base.key().to_owned());
                    let base = reader.load_payload(base).await?;
                    reuse.bytes += json_bytes(std::slice::from_ref(&base));
                    base.decode::<AdmittedBase>()?.ids
                }
                None => Vec::new(),
            };
            admitted.extend(self.admitted_tool_ids);
            match form {
                Messages::Loaded => {
                    for message in &hydrated.messages.loaded {
                        let msg: Value = message.decode()?;
                        admitted.extend(
                            blocks(&msg)
                                .filter(|b| b["type"] == "tool_use")
                                .filter_map(|b| b["id"].as_str())
                                .filter(|id| !self.unadmitted_tool_ids.contains(*id))
                                .map(str::to_owned),
                        );
                    }
                }
                Messages::Referenced => hydrated.admits = Some(self.unadmitted_tool_ids),
            }
            conversation.insert(
                "admitted_tool_ids".into(),
                Value::Array(admitted.into_iter().map(Value::String).collect()),
            );
        }
        conversation.insert("messages".into(), Value::Array(Vec::new()));
        hydrated.loaded_bytes = reuse.bytes;
        Ok(hydrated)
    }
}

#[derive(Deserialize)]
struct PagedSnapshot {
    #[serde(default)]
    instructions: Option<EncodedPayload>,
    #[serde(default)]
    template: Option<EncodedPayload>,
    snapshot: Value,
}

#[derive(Deserialize)]
struct PagedCursor {
    pending: Sequence,
    template: EncodedPayload,
    cursor: Value,
}

fn paged(value: &Value) -> bool {
    value
        .get("version")
        .and_then(Value::as_u64)
        .is_some_and(|v| (2..=4).contains(&v))
}

fn object<'a>(
    value: &'a mut Value,
    pointer: &str,
) -> Result<&'a mut serde_json::Map<String, Value>> {
    value
        .pointer_mut(pointer)
        .and_then(Value::as_object_mut)
        .ok_or_else(|| Error::InvalidState(format!("Claude checkpoint has no {pointer}")))
}

pub(super) async fn hydrate_paged(
    reader: PayloadReader<'_>,
    stored: Value,
    read: &mut HashSet<String>,
    lazy: Lazy,
    form: Messages,
) -> Result<(Value, Option<HydratedConversation>)> {
    advance_snapshot(reader, stored, read, None, (lazy, form))
        .await
        .map(|(head, conversation, _)| (head, conversation))
}

#[derive(Deserialize)]
struct CodeCallPages {
    sequence: Sequence,
    #[serde(default)]
    skip: usize,
}

async fn materialize_compacted(
    reader: PayloadReader<'_>,
    stored: &mut Value,
    read: &mut HashSet<String>,
) -> Result<()> {
    let take_field = |stored: &mut Value, key: &str| {
        stored
            .pointer_mut("/conversation")
            .and_then(Value::as_object_mut)
            .and_then(|c| c.remove(key))
    };
    if let Some(pages) = take_field(stored, "compacted_pages") {
        let seq: Sequence = serde_json::from_value(pages).map_err(Error::InvalidPayload)?;
        let mut compacted = load_sequence(reader, seq, read).await?;
        let conv = object(stored, "/conversation")?;
        if let Some(Value::Array(tail)) = conv.remove("compacted") {
            compacted.extend(tail);
        }
        conv.insert("compacted".into(), Value::Array(compacted));
    }
    if let Some(pages) = take_field(stored, "code_call_pages") {
        let pages: CodeCallPages = serde_json::from_value(pages).map_err(Error::InvalidPayload)?;
        let mut rounds = load_sequence_from(reader, pages.sequence, pages.skip, read).await?;
        let conv = object(stored, "/conversation")?;
        if let Some(Value::Array(tail)) = conv.remove("code_calls") {
            rounds.extend(tail);
        }
        conv.insert("code_calls".into(), Value::Array(rounds));
    }
    Ok(())
}

pub(super) fn hydrate_snapshot<'a>(
    reader: PayloadReader<'a>,
    stored: Value,
    read: &'a mut HashSet<String>,
) -> crate::agent::AgentFuture<'a, Result<Value>> {
    Box::pin(async move {
        let (head, hydrated, _) =
            advance_snapshot(reader, stored, read, None, (Lazy::Whole, Messages::Loaded)).await?;
        match hydrated {
            Some(hydrated) => hydrated.whole(&head),
            None => Ok(head),
        }
    })
}

async fn advance_snapshot(
    reader: PayloadReader<'_>,
    stored: Value,
    read: &mut HashSet<String>,
    previous: Option<HydratedConversation>,
    (lazy, form): (Lazy, Messages),
) -> Result<(Value, Option<HydratedConversation>, Option<Reuse>)> {
    if !paged(&stored) {
        let mut stored = stored;
        if lazy == Lazy::Whole {
            materialize_compacted(reader, &mut stored, read).await?;
        }
        return Ok((stored, None, None));
    }
    let conversation: PagedConversation =
        serde_json::from_value(stored.clone()).map_err(Error::InvalidPayload)?;
    let paged: PagedSnapshot = serde_json::from_value(stored).map_err(Error::InvalidPayload)?;
    let mut snapshot = paged.snapshot;
    let mut reuse = Reuse::default();
    let hydrated = conversation
        .advance(
            reader,
            object(&mut snapshot, "/conversation")?,
            read,
            previous,
            &mut reuse,
            (lazy, form),
        )
        .await?;
    load_context(
        reader,
        paged.instructions,
        paged.template,
        &mut snapshot,
        read,
    )
    .await?;
    Ok((snapshot, Some(hydrated), Some(reuse)))
}

async fn load_context(
    reader: PayloadReader<'_>,
    instructions: Option<EncodedPayload>,
    template: Option<EncodedPayload>,
    snapshot: &mut Value,
    read: &mut HashSet<String>,
) -> Result<()> {
    if let Some(instructions) = instructions {
        read.insert(instructions.key().to_owned());
        let text: String = reader.load_payload(instructions).await?.decode()?;
        object(snapshot, "/context")?.insert("text".into(), Value::String(text));
    }
    if let Some(template) = template {
        let key = template.key().to_owned();
        read.insert(key.clone());
        if prefix(&key).is_none() {
            let loaded: Prefix = reader.load_payload(template).await?.decode()?;
            keep_prefix(&key, &std::sync::Arc::new(loaded));
        }
        object(snapshot, "/context")?.insert("template".into(), Value::String(key));
    }
    Ok(())
}

#[derive(Clone)]
pub(crate) struct DeferredSnapshot {
    head: Value,
    stored: Value,
    messages: bool,
}

impl DeferredSnapshot {
    pub(super) fn into_parts(self) -> (Value, Value, bool) {
        (self.head, self.stored, self.messages)
    }
}

pub(super) fn deferrable(stored: &Value) -> Result<Option<bool>> {
    if !paged(stored) {
        return Ok(None);
    }
    let conversation = PagedConversation::deserialize(stored).map_err(Error::InvalidPayload)?;
    Ok(Some(conversation.messages.count() != Some(0)))
}

pub(super) async fn hydrate_head(
    reader: PayloadReader<'_>,
    stored: &Value,
    read: &mut HashSet<String>,
) -> Result<Value> {
    assert!(
        paged(stored),
        "only a paged checkpoint defers its conversation"
    );
    let conversation = PagedConversation::deserialize(stored).map_err(Error::InvalidPayload)?;
    let paged = PagedSnapshot::deserialize(stored).map_err(Error::InvalidPayload)?;
    let mut snapshot = paged.snapshot;
    let head = object(&mut snapshot, "/conversation")?;
    head.insert("messages".into(), Value::Array(Vec::new()));
    if conversation.version >= 3 {
        let admitted = conversation
            .admitted_tool_ids
            .into_iter()
            .map(Value::String)
            .collect();
        head.insert("admitted_tool_ids".into(), Value::Array(admitted));
    }
    load_context(
        reader,
        paged.instructions,
        paged.template,
        &mut snapshot,
        read,
    )
    .await?;
    Ok(snapshot)
}

async fn hydrate_cursor_inner(
    reader: PayloadReader<'_>,
    stored: Value,
    read: &mut HashSet<String>,
    lazy: Lazy,
) -> Result<(Value, Option<HydratedConversation>)> {
    if !paged(&stored) {
        return Ok((stored, None));
    }
    let conversation: PagedConversation =
        serde_json::from_value(stored.clone()).map_err(Error::InvalidPayload)?;
    let paged: PagedCursor = serde_json::from_value(stored).map_err(Error::InvalidPayload)?;
    let pending = load_sequence(reader, paged.pending, read).await?;
    let prompt: serde_json::Map<String, Value> =
        reader.load_payload(paged.template).await?.decode()?;
    let mut cursor = paged.cursor;
    let hydrated = conversation
        .advance(
            reader,
            object(&mut cursor, "/snapshot/conversation")?,
            read,
            None,
            &mut Reuse::default(),
            (lazy, Messages::Loaded),
        )
        .await?;
    object(&mut cursor, "")?.insert("pending".into(), Value::Array(pending));
    object(&mut cursor, "/template")?.extend(prompt);
    Ok((cursor, Some(hydrated)))
}

pub(super) async fn hydrate_cursor_paged(
    reader: PayloadReader<'_>,
    stored: Value,
    read: &mut HashSet<String>,
) -> Result<(Value, Option<HydratedConversation>)> {
    hydrate_cursor_inner(reader, stored, read, Lazy::Compacted).await
}

pub(super) fn assemble_cursor(
    mut head: Value,
    pages: &crate::agent::ContinuationPages,
) -> Result<Value> {
    write_pages(
        object(&mut head, "/snapshot/conversation")?,
        &pages.messages,
        pages.code_calls.as_deref(),
        pages.compacted.as_deref(),
        pages.compacted_pages.as_ref(),
        true,
    )?;
    Ok(head)
}

pub(super) async fn hydrate_cursor(
    reader: PayloadReader<'_>,
    stored: Value,
    read: &mut HashSet<String>,
) -> Result<Value> {
    let (mut cursor, hydrated) = hydrate_cursor_inner(reader, stored, read, Lazy::Whole).await?;
    if let Some(hydrated) = hydrated {
        write_pages(
            object(&mut cursor, "/snapshot/conversation")?,
            &hydrated.messages.loaded,
            hydrated.code_calls.as_ref().map(|s| s.loaded.as_slice()),
            hydrated.compacted.as_ref().map(|s| s.loaded.as_slice()),
            None,
            false,
        )?;
    }
    Ok(cursor)
}

async fn record(reader: PayloadReader<'_>, key: &str) -> Result<Value> {
    reader
        .load_payload(EncodedPayload::by_key(key))
        .await?
        .decode()
}

pub(super) async fn hydrate_receipt(
    reader: PayloadReader<'_>,
    mut receipt: Value,
) -> Result<Value> {
    let Some(Value::String(key)) = receipt
        .as_object_mut()
        .and_then(|fields| fields.remove("content_record"))
    else {
        return Ok(receipt);
    };
    let message = record(reader, &key).await?;
    let content = message.get("content").cloned().ok_or_else(|| {
        Error::InvalidState(format!("Claude message record {key} has no content"))
    })?;
    object(&mut receipt, "")?.insert("content".into(), content);
    Ok(receipt)
}

pub(super) async fn hydrate_output(reader: PayloadReader<'_>, mut output: Value) -> Result<Value> {
    let Some(Value::String(key)) = output
        .as_object_mut()
        .and_then(|fields| fields.remove("final_record"))
    else {
        return Ok(output);
    };
    let message = record(reader, &key).await?;
    let text = blocks(&message)
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect::<String>();
    object(&mut output, "")?.insert("final_message".into(), Value::String(text));
    Ok(output)
}

fn based(checkpoint: &Value) -> Result<Vec<crate::Message>> {
    let raw = serde_json::value::to_raw_value(checkpoint).map_err(Error::InvalidPayload)?;
    super::ClaudeFold::based(&raw)
        .map_err(|e| Error::InvalidState(format!("a Claude checkpoint holds no messages: {e}")))
}

fn same(left: &crate::Message, right: &crate::Message) -> Result<bool> {
    Ok(serde_json::to_value(left).map_err(Error::InvalidPayload)?
        == serde_json::to_value(right).map_err(Error::InvalidPayload)?)
}

fn steer_fact(
    turn: &str,
    steer: &nanocode_durability::UnfinishedSteer,
    metadata: &Value,
) -> Result<SeedFact> {
    use nanocode_durability::facts::{Fact, Input, InputKind};
    Ok(Fact::Input(Input {
        turn: turn.to_owned(),
        kind: InputKind::Steer {
            message_id: steer.message_id.clone(),
        },
        value: serde_json::value::to_raw_value(&steer.input).map_err(Error::InvalidPayload)?,
        metadata: serde_json::value::to_raw_value(metadata).map_err(Error::InvalidPayload)?,
        hand: None,
        first: None,
        session_id: None,
        item_id: None,
    }))
}

async fn unfinished_facts(
    reader: PayloadReader<'_>,
    checkpoint: Option<&Value>,
    snapshot: Option<(&Value, u32)>,
    unfinished: &UnfinishedTurn,
) -> Result<Vec<SeedFact>> {
    use nanocode_durability::facts::{
        BlockRef, EffectResult, Fact, Intent, IntentTarget, ModelOut,
    };
    let invalid = |what: &str| Error::InvalidState(format!("a Claude unfinished turn: {what}"));
    let turn = &unfinished.turn;
    let (mut models, mut calls) = (Vec::new(), Vec::new());
    for step in &unfinished.steps {
        match step.kind.as_str() {
            "model_call" => models.push((
                step.key
                    .strip_prefix("model-")
                    .and_then(|s| s.parse::<u32>().ok())
                    .ok_or_else(|| invalid("a model step has no index"))?,
                step,
            )),
            "tool" => calls.push(step),
            other => return Err(invalid(&format!("a step of kind {other}"))),
        }
    }
    nanocode_sync::sort::insertion_by(&mut models, |a, b| a.0.cmp(&b.0));
    let mut facts = Vec::new();
    let mut steers: Vec<_> = unfinished
        .steers
        .iter()
        .filter(|s| snapshot.is_none_or(|(_, read)| s.index > read))
        .collect();
    if let Some((snapshot, _)) = snapshot {
        let settled = checkpoint.map(based).transpose()?.unwrap_or_default();
        let inflight = based(snapshot)?;
        if inflight.len() <= settled.len() {
            return Err(invalid("its continuation holds no prompt"));
        }
        for (l, r) in settled.iter().zip(&inflight) {
            if !same(l, r)? {
                return Err(invalid(
                    "its continuation rewrites the settled conversation",
                ));
            }
        }
        let prompt: nanocode_agent_core::input::Prompt =
            serde_json::from_value(unfinished.prompt.clone()).map_err(Error::InvalidPayload)?;
        let queued = crate::prompt::messages(&prompt).map_err(|e| invalid(&e.to_string()))?;
        let ([queued], [user, between @ ..]) = (queued.as_slice(), &inflight[settled.len()..])
        else {
            return Err(invalid("its prompt is not one message"));
        };
        let admitted = if same(queued, user)? {
            super::ClaudeDecision::Admitted { input: 0 }
        } else {
            let at = (0..user.content.len())
                .find(|at| {
                    user.content[*at..]
                        .iter()
                        .zip(&queued.content)
                        .filter(|(l, r)| l == r)
                        .count()
                        == queued.content.len()
                })
                .ok_or_else(|| invalid("its continuation does not hold its prompt"))?;
            super::ClaudeDecision::Admit {
                input: 0,
                before: user.content[..at].to_vec(),
                after: user.content[at + queued.content.len()..].to_vec(),
            }
        };
        facts.push(seed(turn, admitted)?);
        for message in between {
            facts.push(seed(turn, super::ClaudeDecision::Message(message.clone()))?);
        }
    }
    let (mut open, mut calls_out) = (false, 0_u32);
    let mut inflight = unfinished.retired_model_calls + 1;
    let last = models.last().map(|(i, _)| *i);
    for (index, model) in &models {
        let (bound, rest): (Vec<_>, Vec<_>) = steers
            .into_iter()
            .partition(|s| s.model_call.is_some_and(|c| c <= *index));
        steers = rest;
        for steer in bound {
            facts.push(steer_fact(turn, steer, &Value::Null)?);
            facts.push(seed(turn, super::ClaudeDecision::Admitted { input: 0 })?);
        }
        let Some(output) = &model.output else {
            open = true;
            inflight = *index;
            continue;
        };
        if open {
            return Err(invalid("a model call follows an unsettled tool round"));
        }
        calls_out += 1;
        inflight = index + 1;
        let mut response = hydrate_receipt(reader, output.clone()).await?;
        let content = response["content"]
            .as_array()
            .ok_or_else(|| invalid("its model call holds no content"))?
            .clone();
        let round: Vec<_> = calls
            .iter()
            .filter(|call| {
                content
                    .iter()
                    .any(|b| b["type"] == "tool_use" && b["id"] == call.input["id"])
            })
            .collect();
        if Some(*index) == last && round.iter().any(|c| c.output.is_none()) {
            object(&mut response, "")?.remove("usage");
        }
        let model_out = unfinished.first + facts.len() as u64;
        facts.push(Fact::ModelOut(ModelOut {
            turn: turn.clone(),
            response: serde_json::value::to_raw_value(&response).map_err(Error::InvalidPayload)?,
            content: None,
            duration_ns: None,
            attempt: None,
            time_to_first_event_ns: None,
            time_to_first_output_ns: None,
            replayed: false,
        }));
        let mut results = Vec::new();
        for call in round {
            let id = call.input["id"]
                .as_str()
                .ok_or_else(|| invalid("a call has no id"))?;
            let block = content
                .iter()
                .position(|b| b["type"] == "tool_use" && b["id"].as_str() == Some(id))
                .ok_or_else(|| invalid("a call is not in its model output"))?;
            facts.push(Fact::Intent(Intent {
                turn: Some(turn.clone()),
                call_id: id.to_owned(),
                tool: call.input["name"]
                    .as_str()
                    .ok_or_else(|| invalid("a call has no name"))?
                    .to_owned(),
                target: IntentTarget::ToolUse(BlockRef {
                    model_out,
                    block: u32::try_from(block).map_err(|e| invalid(&e.to_string()))?,
                }),
                cell: false,
            }));
            let Some(output) = &call.output else {
                open = true;
                continue;
            };
            let result: crate::ContentBlock = serde_json::from_value(
                hydrate_output(reader, output.clone()).await?["result"].clone(),
            )
            .map_err(Error::InvalidPayload)?;
            let crate::ContentBlock::ToolResult {
                content, is_error, ..
            } = result
            else {
                return Err(invalid("a settled call holds no tool result"));
            };
            let wire = super::tool_output(&content, is_error.unwrap_or(false), None)
                .map_err(Error::InvalidPayload)?;
            results.push(Fact::EffectResult(EffectResult {
                call_id: id.to_owned(),
                output: serde_json::value::to_raw_value(&wire).map_err(Error::InvalidPayload)?,
                duration_ns: None,
                status: None,
                tool: None,
                structured_result: None,
            }));
        }
        facts.extend(results);
    }
    let reissued = models.last().is_none_or(|(_, m)| m.output.is_none());
    for steer in steers {
        let after = if reissued && steer.accepted_after >= inflight {
            calls_out + 1
        } else {
            calls_out
        };
        let meta = serde_json::json!({ nanocode_durability::facts::PENDING_AFTER: after });
        facts.push(steer_fact(turn, steer, &meta)?);
    }
    Ok(facts)
}

fn seed(turn: &str, decision: super::ClaudeDecision) -> Result<SeedFact> {
    let fact = super::facts::decided(true, turn, decision)
        .map_err(|e| Error::InvalidState(format!("a Claude seed fact: {e}")))?;
    fact.try_map(
        |value| Ok(value.clone()),
        |decision| serde_json::value::to_raw_value(decision).map_err(Error::InvalidPayload),
    )
}

impl CheckpointFormat for ClaudeCheckpointFormat {
    fn family(&self) -> HarnessFamily {
        HarnessFamily::Claude
    }

    fn owns(&self, checkpoint: &Value) -> bool {
        checkpoint.get("provider").and_then(Value::as_str) == Some("claude")
    }

    fn hydrate<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        stored: Value,
    ) -> FormatFuture<'a, Result<Value>> {
        Box::pin(async move { hydrate_snapshot(reader, stored, &mut HashSet::new()).await })
    }

    fn hydrate_noting<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        stored: Value,
        read: &'a mut HashSet<String>,
    ) -> FormatFuture<'a, Result<Value>> {
        Box::pin(hydrate_snapshot(reader, stored, read))
    }

    fn hydrate_deferred<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        stored: &'a Value,
        read: &'a mut HashSet<String>,
    ) -> FormatFuture<'a, Result<Option<Checkpoint>>> {
        Box::pin(async move {
            let Some(messages) = deferrable(stored)? else {
                return Ok(None);
            };
            let head = hydrate_head(reader, stored, read).await?;
            let deferred = DeferredSnapshot {
                head: head.clone(),
                stored: stored.clone(),
                messages,
            };
            Ok(Some(Checkpoint::typed(head, Hydrated::new(deferred))))
        })
    }

    fn hydrate_typed<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        stored: Value,
        read: &'a mut HashSet<String>,
    ) -> FormatFuture<'a, Result<(Checkpoint, Option<Hydrated>)>> {
        Box::pin(async move {
            let (head, conv, _) =
                advance_snapshot(reader, stored, read, None, (Lazy::Whole, Messages::Loaded))
                    .await?;
            Ok(typed_checkpoint(head, conv))
        })
    }

    fn advance_typed<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        stored: Value,
        read: &'a mut HashSet<String>,
        previous: Previous,
    ) -> FormatFuture<'a, Result<Advanced>> {
        Box::pin(async move {
            let earlier = previous
                .hydrated
                .and_then(Hydrated::take::<TypedSnapshot>)
                .map(|t| t.conversation);
            let (head, conv, reuse) = advance_snapshot(
                reader,
                stored,
                read,
                earlier,
                (Lazy::Whole, Messages::Loaded),
            )
            .await?;
            let (checkpoint, hydrated) = typed_checkpoint(head, conv);
            Ok(match reuse {
                Some(r) if r.reused > 0 => Advanced {
                    checkpoint,
                    hydrated,
                    whole: false,
                    reused: r.reused,
                    decoded: r.decoded,
                },
                Some(r) => Advanced {
                    decoded: r.decoded,
                    ..Advanced::whole(checkpoint, hydrated)
                },
                None => Advanced::whole(checkpoint, hydrated),
            })
        })
    }

    fn hydrate_cursor<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        continuation: Value,
    ) -> FormatFuture<'a, Result<Option<Value>>> {
        Box::pin(async move {
            hydrate_cursor(reader, continuation, &mut HashSet::new())
                .await
                .map(Some)
        })
    }

    fn hydrate_continuation<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        continuation: Value,
    ) -> FormatFuture<'a, Result<Option<Value>>> {
        Box::pin(async move {
            let mut continuation =
                hydrate_cursor(reader, continuation, &mut HashSet::new()).await?;
            let Some(mut snapshot) = continuation
                .get_mut("snapshot")
                .map(Value::take)
                .filter(|s| self.owns(s))
            else {
                return Ok(None);
            };
            let base = continuation.get("pending_base").and_then(Value::as_u64);
            if let (Some(pending), Some(conversation)) = (
                continuation
                    .get_mut("pending")
                    .and_then(Value::as_array_mut),
                snapshot
                    .get_mut("conversation")
                    .and_then(Value::as_object_mut),
            ) {
                let mut pending = std::mem::take(pending);
                if let Some(base) = base {
                    let prefix = usize::try_from(base)
                        .ok()
                        .and_then(|b| {
                            conversation
                                .get("messages")
                                .and_then(Value::as_array)
                                .and_then(|m| m.get(..b))
                        })
                        .ok_or_else(|| {
                            Error::InvalidState(
                                "Claude continuation pending prefix exceeds its conversation"
                                    .to_owned(),
                            )
                        })?;
                    pending.splice(0..0, prefix.iter().cloned());
                }
                if !pending.is_empty() {
                    conversation.insert("messages".into(), Value::Array(pending));
                    conversation.insert("summary".into(), Value::String(String::new()));
                }
            }
            Ok(Some(snapshot))
        })
    }

    fn session_checkpoint(
        &self,
        record: &SessionRecord,
        checkpoint: Value,
    ) -> Result<SessionCheckpoint> {
        crate::session_checkpoint(&record.session_id, record.lineage.clone(), checkpoint)
            .map_err(|e| Error::InvalidState(e.to_string()))
    }

    fn thinking(
        &self,
        _record: &SessionRecord,
        checkpoint: &Value,
    ) -> Result<nanocode_agent_core::Thinking> {
        crate::agent::checkpoint_thinking(checkpoint)
            .map_err(|e| Error::InvalidState(e.to_string()))
    }

    fn service_tier(&self, checkpoint: &Value) -> Result<Option<nanocode_agent_core::ServiceTier>> {
        let fast_mode = match checkpoint.get("fast_mode") {
            None | Some(Value::Null) => false,
            Some(v) => serde_json::from_value(v.clone()).map_err(Error::InvalidPayload)?,
        };
        Ok(Some(nanocode_agent_core::ServiceTier::from_fast_mode(
            fast_mode,
        )))
    }

    fn transcript(&self, checkpoint: &Value, turns: &[AdmittedTurn<'_>]) -> Vec<TranscriptItem> {
        claude_transcript(checkpoint, &admitted_prompts(turns))
    }

    fn seed_facts(
        &self,
        turn: &str,
        checkpoint: &Value,
        _prompted: &[SeedFact],
    ) -> Result<Option<Vec<SeedFact>>> {
        let raw = serde_json::value::to_raw_value(checkpoint).map_err(Error::InvalidPayload)?;
        super::ClaudeFold::seeded(&raw)
            .map_err(|e| Error::InvalidState(format!("a Claude checkpoint seeds no facts: {e}")))?
            .into_iter()
            .map(|d| seed(turn, d))
            .collect::<Result<Vec<_>>>()
            .map(Some)
    }

    fn unfinished_facts<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        checkpoint: Option<&'a Value>,
        unfinished: &'a UnfinishedTurn,
    ) -> FormatFuture<'a, Result<Option<UnfinishedFacts>>> {
        Box::pin(async move {
            let read = unfinished
                .continuation
                .as_ref()
                .and_then(|c| c["cursor"]["steers"].as_u64())
                .map(u32::try_from)
                .transpose()
                .map_err(|e| Error::InvalidState(e.to_string()))?
                .unwrap_or(0);
            let snapshot = match unfinished.continuation.clone() {
                Some(cont) => Some(self.hydrate_continuation(reader, cont).await?.ok_or_else(
                    || {
                        Error::InvalidState(
                            "a Claude unfinished turn holds another format's continuation"
                                .to_owned(),
                        )
                    },
                )?),
                None => None,
            };
            Ok(Some(UnfinishedFacts {
                settled: Vec::new(),
                turn: unfinished_facts(
                    reader,
                    checkpoint,
                    snapshot.as_ref().map(|s| (s, read)),
                    unfinished,
                )
                .await?,
            }))
        })
    }

    fn thinking_typed(
        &self,
        record: &SessionRecord,
        head: &Value,
        _hydrated: &Hydrated,
    ) -> Option<Result<nanocode_agent_core::Thinking>> {
        Some(self.thinking(record, head))
    }

    fn service_tier_typed(
        &self,
        head: &Value,
        _hydrated: &Hydrated,
    ) -> Option<Result<Option<nanocode_agent_core::ServiceTier>>> {
        Some(self.service_tier(head))
    }

    fn transcript_typed(
        &self,
        hydrated: &Hydrated,
        turns: &[AdmittedTurn<'_>],
    ) -> Option<Vec<TranscriptItem>> {
        let checkpoint = hydrated.get::<TypedSnapshot>()?.render().ok()?;
        Some(claude_transcript(&checkpoint, &admitted_prompts(turns)))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PromptPart {
    Text(String),
    Media,
}

struct AdmittedPrompt {
    parts: Vec<PromptPart>,
    steers: usize,
}

fn admitted_prompts(turns: &[AdmittedTurn<'_>]) -> Vec<AdmittedPrompt> {
    turns
        .iter()
        .filter_map(|turn| {
            let input = turn.input;
            if input["provider"] != "claude" || input["kind"] != "prompt" {
                return None;
            }
            let parts = match &input["prompt"]["instruction"] {
                Value::String(text) => vec![PromptPart::Text(text.clone())],
                Value::Array(items) => items
                    .iter()
                    .map(|item| match item["type"].as_str() {
                        Some("text") => {
                            PromptPart::Text(item["text"].as_str().unwrap_or_default().to_owned())
                        }
                        _ => PromptPart::Media,
                    })
                    .collect(),
                _ => return None,
            };
            Some(AdmittedPrompt {
                parts,
                steers: turn.steers,
            })
        })
        .collect()
}

fn blocks(message: &Value) -> impl Iterator<Item = &Value> {
    message["content"].as_array().into_iter().flatten()
}

fn prompt_parts(message: &Value) -> Vec<PromptPart> {
    blocks(message)
        .filter_map(|b| match b["type"].as_str()? {
            "text" => Some(PromptPart::Text(b["text"].as_str()?.to_owned())),
            "image" | "document" => Some(PromptPart::Media),
            _ => None,
        })
        .collect()
}

fn prompt_display(message: &Value) -> String {
    let (mut text, mut images, mut documents) = (String::new(), 0, 0);
    for block in blocks(message) {
        match block["type"].as_str() {
            Some("text") => text.push_str(block["text"].as_str().unwrap_or_default()),
            Some("image") => {
                images += 1;
                text.push_str(&format!("[Image #{images}]"));
            }
            Some("document") => {
                documents += 1;
                text.push_str(&format!("[Document #{documents}]"));
            }
            _ => {}
        }
    }
    text
}

fn recovery_notice(message: &Value, notices: &[&str]) -> bool {
    let mut text = String::new();
    for block in blocks(message) {
        match block["text"].as_str() {
            Some(part) if block["type"] == "text" => text.push_str(part),
            _ => return false,
        }
    }
    notices.contains(&text.as_str())
}

fn tool_output(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item["type"].as_str()? {
                "text" => item["text"].as_str().map(str::to_owned),
                "image" => Some("[image]".to_owned()),
                "document" => Some("[document]".to_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn user_rows(messages: &[&Value], notices: &[&str], items: &mut Vec<TranscriptItem>) {
    for message in messages {
        if !recovery_notice(message, notices) {
            let text = prompt_display(message);
            if !text.is_empty() {
                items.push(TranscriptItem::User(text));
            }
        }
    }
}

fn summary_message(message: &Value) -> Option<String> {
    if message["role"] != "user" {
        return None;
    }
    blocks(message).find_map(|b| match b["type"].as_str() {
        Some("compaction") => Some(b["content"].as_str().unwrap_or_default().to_owned()),
        Some("text") => b["text"]
            .as_str()?
            .strip_prefix(crate::agent::COMPACT_CONTINUED)
            .map(|s| s.trim_start().to_owned()),
        _ => None,
    })
}

fn claude_transcript(checkpoint: &Value, prompts: &[AdmittedPrompt]) -> Vec<TranscriptItem> {
    let mut items = Vec::new();
    let conversation = &checkpoint["conversation"];
    let compacted = conversation["compacted"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let raw_messages = conversation["messages"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    if compacted.is_empty() {
        for summary in raw_messages.iter().filter_map(summary_message).chain(
            conversation["summary"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        ) {
            items.push(TranscriptItem::Assistant(format!(
                "Retained conversation summary:\n{summary}"
            )));
        }
    }
    let notices: Vec<_> = conversation["recovery_notices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let messages: Vec<_> = compacted
        .iter()
        .chain(raw_messages)
        .filter(|m| summary_message(m).is_none())
        .collect();
    let is_receipt = |m: &Value| blocks(m).any(|b| b["type"] == "tool_result");
    let mut children = HashMap::<&str, Vec<(&str, &Value)>>::new();
    let mut outcomes = HashMap::<&str, &str>::new();
    for round in conversation["code_calls"].as_array().into_iter().flatten() {
        let Some(receipt_id) = round["tool_use_id"].as_str() else {
            continue;
        };
        let origin = round["origin_call_id"].as_str();
        for call in round["calls"].as_array().into_iter().flatten() {
            if let Some(call_id) = call["call_id"].as_str() {
                outcomes.insert(call_id, call["status"].as_str().unwrap_or("unknown"));
                let cell = call["parent_call_id"]
                    .as_str()
                    .or(origin)
                    .unwrap_or(receipt_id);
                children.entry(receipt_id).or_default().push((cell, call));
            }
        }
    }
    let mut replayed_children = HashSet::new();
    let (mut next_prompt, mut index) = (0, 0);
    while let Some(&message) = messages.get(index) {
        match message["role"].as_str() {
            Some("system") => {
                index += 1;
                continue;
            }
            Some("assistant") => {
                for block in blocks(message) {
                    match block["type"].as_str() {
                        Some("text") => {
                            if let Some(t) = block["text"].as_str() {
                                items.push(TranscriptItem::Assistant(t.into()));
                            }
                        }
                        Some("thinking") => {
                            if let Some(t) =
                                block["thinking"].as_str().filter(|t| !t.trim().is_empty())
                            {
                                items.push(TranscriptItem::Reasoning(t.into()));
                            }
                        }
                        Some("tool_use" | "server_tool_use") => items.push(TranscriptItem::Tool {
                            call_id: block["id"].as_str().unwrap_or_default().into(),
                            name: block["name"].as_str().unwrap_or_default().into(),
                            arguments: block["input"].to_string(),
                            parent_call_id: None,
                        }),
                        Some("mcp_tool_use") => items.push(TranscriptItem::Tool {
                            call_id: block["id"].as_str().unwrap_or_default().into(),
                            name: format!(
                                "mcp__{}__{}",
                                block["server_name"].as_str().unwrap_or_default(),
                                block["name"].as_str().unwrap_or_default()
                            ),
                            arguments: block["input"].to_string(),
                            parent_call_id: None,
                        }),
                        _ => {}
                    }
                }
                index += 1;
                continue;
            }
            _ if is_receipt(message) => {
                for block in blocks(message).filter(|b| b["type"] == "tool_result") {
                    let parent = block["tool_use_id"].as_str().unwrap_or_default();
                    for &(cell, call) in children.get(parent).into_iter().flatten() {
                        let call_id = call["call_id"].as_str().unwrap_or_default();
                        if !replayed_children.insert(call_id) {
                            continue;
                        }
                        items.push(TranscriptItem::Tool {
                            call_id: call_id.into(),
                            name: call["name"].as_str().unwrap_or_default().into(),
                            arguments: call["input"].to_string(),
                            parent_call_id: Some(cell.into()),
                        });
                        let outcome = match outcomes.get(call_id).copied() {
                            Some("completed") => ToolOutcome::Completed,
                            Some("failed") => ToolOutcome::Failed,
                            _ => ToolOutcome::Unknown,
                        };
                        items.push(TranscriptItem::tool_result(call_id, "", outcome));
                    }
                    items.push(TranscriptItem::tool_result(
                        parent,
                        &tool_output(&block["content"]),
                        if block["is_error"].as_bool() == Some(true) {
                            ToolOutcome::Failed
                        } else {
                            ToolOutcome::Completed
                        },
                    ));
                }
                let content: Vec<_> = blocks(message)
                    .filter(|b| b["type"] != "tool_result")
                    .cloned()
                    .collect();
                if !content.is_empty() {
                    user_rows(
                        &[&serde_json::json!({ "content": content })],
                        &notices,
                        &mut items,
                    );
                }
                index += 1;
                continue;
            }
            _ => {}
        }
        let end = messages[index..]
            .iter()
            .position(|m| m["role"].as_str() != Some("user") || is_receipt(m))
            .map_or(messages.len(), |off| index + off);
        let run = &messages[index..end];
        index = end;
        let mut segment = Vec::new();
        let mut steers = None;
        for &msg in run {
            let parts = prompt_parts(msg);
            let Some(offset) = prompts
                .get(next_prompt..)
                .and_then(|rest| rest.iter().position(|p| p.parts == parts))
            else {
                segment.push(msg);
                continue;
            };
            match steers {
                Some(n) => user_rows(
                    &segment[segment.len().saturating_sub(n)..],
                    &notices,
                    &mut items,
                ),
                None if offset == 0 => {}
                None => user_rows(&segment, &notices, &mut items),
            }
            segment.clear();
            steers = Some(prompts[next_prompt + offset].steers);
            next_prompt += offset + 1;
            items.push(TranscriptItem::User(prompt_display(msg)));
        }
        let slice = match steers {
            Some(n) => &segment[segment.len().saturating_sub(n)..],
            None => &segment,
        };
        user_rows(slice, &notices, &mut items);
    }
    items
}
