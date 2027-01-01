use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use nanocode_agent_core::TurnUsage;
use nanocode_durability::{
    Checkpoint, DurableSession, EncodedPayload, Error, Hydrated, PagedWriter, PayloadReader,
    Prepared, Result, Sequence, SequenceLog, load_sequence, sequence_references,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};

use crate::{
    client::responses::{ContentItem, MessageRole, ResponseHistory, ResponseItem},
    execution::{ExecutionContinuation, ExecutionOutput},
    session::{SessionSnapshot, SessionSnapshotHead},
};

type Fields = BTreeMap<String, Box<RawValue>>;

fn fields(json: &str) -> Result<Fields> {
    serde_json::from_str(json).map_err(Error::InvalidPayload)
}

fn raw<T: Serialize + ?Sized>(value: &T) -> Result<Box<RawValue>> {
    serde_json::value::to_raw_value(value).map_err(Error::InvalidPayload)
}

fn split_response(json: &str, key: &str) -> Result<Option<(Fields, Fields, Box<RawValue>)>> {
    let receipt = fields(json)?;
    let Some(mut resp) = receipt
        .get("response")
        .map(|r| fields(r.get()))
        .transpose()?
    else {
        return Ok(None);
    };
    let Some(val) = resp.remove(key) else {
        return Ok(None);
    };
    Ok(Some((receipt, resp, val)))
}

pub(crate) fn prepare_receipt(json: &str) -> Result<EncodedPayload> {
    let Some((mut receipt, mut resp, items)) = split_response(json, "output_items")? else {
        return Ok(EncodedPayload::from_json(json.into()));
    };
    let items: Vec<Box<RawValue>> =
        serde_json::from_str(items.get()).map_err(Error::InvalidPayload)?;
    let records: Vec<_> = items
        .iter()
        .map(|i| EncodedPayload::from_json(i.get().into()))
        .collect();
    let keys: Vec<_> = records.iter().map(EncodedPayload::reference).collect();
    resp.insert("output_records".into(), raw(&keys)?);
    receipt.insert("response".into(), raw(&resp)?);
    Ok(EncodedPayload::encode(&receipt)?.with_payloads(records))
}

pub(crate) async fn restore_receipt(reader: PayloadReader<'_>, json: String) -> Result<String> {
    let Some((mut receipt, mut resp, keys)) = split_response(&json, "output_records")? else {
        return Ok(json);
    };
    let keys: Vec<EncodedPayload> =
        serde_json::from_str(keys.get()).map_err(Error::InvalidPayload)?;
    let items = reader
        .load_payloads(keys)
        .await?
        .iter()
        .map(|i| i.json().map(str::to_owned))
        .collect::<Result<Vec<_>>>()?;
    resp.insert(
        "output_items".into(),
        RawValue::from_string(format!("[{}]", items.join(","))).map_err(Error::InvalidPayload)?,
    );
    receipt.insert("response".into(), raw(&resp)?);
    serde_json::to_string(&receipt).map_err(Error::InvalidPayload)
}

fn assistant_text(item: &ResponseItem) -> Option<String> {
    let ResponseItem::Message {
        role: MessageRole::Assistant,
        content,
        ..
    } = item
    else {
        return None;
    };
    Some(
        content
            .iter()
            .filter_map(|p| match p {
                ContentItem::OutputText { text, .. } | ContentItem::Refusal { refusal: text } => {
                    Some(&**text)
                }
                _ => None,
            })
            .collect(),
    )
}

#[derive(Serialize)]
struct ReferencedOutput<'a> {
    final_record: EncodedPayload,
    usage: &'a TurnUsage,
}

fn completion_output(history: &ResponseHistory, output: &ExecutionOutput) -> Result<Box<RawValue>> {
    let referenced = history
        .iter_rev()
        .next()
        .filter(|i| {
            !output.final_message.is_empty()
                && assistant_text(i).as_deref() == Some(output.final_message.as_str())
        })
        .map(EncodedPayload::encode)
        .transpose()?;
    match referenced {
        Some(record) => raw(&ReferencedOutput {
            final_record: record.reference(),
            usage: &output.usage,
        }),
        None => raw(output),
    }
}

pub(crate) async fn restore_output(
    reader: PayloadReader<'_>,
    mut output: Value,
) -> Result<ExecutionOutput> {
    if let Some(Value::String(key)) = output
        .as_object_mut()
        .and_then(|f| f.remove("final_record"))
    {
        let item: ResponseItem = reader
            .load_payload(EncodedPayload::by_key(&key))
            .await?
            .decode()?;
        let text = assistant_text(&item).ok_or_else(|| {
            Error::InvalidState(format!(
                "Codex output record {key} is not an assistant message"
            ))
        })?;
        output["final_message"] = Value::String(text);
    }
    serde_json::from_value(output).map_err(Error::InvalidPayload)
}

#[derive(Deserialize, Serialize)]
struct Continuation {
    state: Box<RawValue>,
    history: Sequence,
    prefix: Sequence,
}

pub(crate) fn prepare_continuation(
    value: ExecutionContinuation,
    known: &HashSet<String>,
) -> Result<Prepared> {
    let mut writer = PagedWriter::new(known);
    let history = writer.sequence(&value.history)?;
    let prefix = writer.sequence(&value.prefix)?;
    let state = RawValue::from_string(value.state_json).map_err(Error::InvalidPayload)?;
    writer.finish(&Continuation {
        state,
        history,
        prefix,
    })
}

#[derive(Clone)]
pub(crate) struct HydratedSnapshot {
    pub(crate) snapshot: SessionSnapshot,
    history: SequenceLog,
    prefix: Option<Vec<EncodedPayload>>,
}

impl HydratedSnapshot {
    fn into_resumed(self) -> (SessionSnapshot, ContinuationCache) {
        let cache = ContinuationCache {
            history: self.snapshot.shared_history().clone(),
            history_log: self.history,
            ..ContinuationCache::default()
        };
        (self.snapshot, cache)
    }
}

pub(crate) struct AdvancedSnapshot {
    pub(crate) hydrated: HydratedSnapshot,
    pub(crate) keys: HashSet<String>,
    pub(crate) reused: usize,
    pub(crate) decoded: usize,
}

#[derive(Default)]
struct Earlier {
    history: ResponseHistory,
    log: SequenceLog,
    prefix: Option<Arc<[ResponseItem]>>,
    prefix_references: Option<Vec<EncodedPayload>>,
}

pub(crate) async fn advance_snapshot(
    reader: PayloadReader<'_>,
    saved: Snapshot,
    previous: HydratedSnapshot,
) -> Result<AdvancedSnapshot> {
    let (_, history, prefix) = previous.snapshot.into_context_parts();
    advance_parts(
        reader,
        saved,
        Earlier {
            history,
            log: previous.history,
            prefix,
            prefix_references: previous.prefix,
        },
    )
    .await
}

async fn advance_parts(
    reader: PayloadReader<'_>,
    saved: Snapshot,
    mut earlier: Earlier,
) -> Result<AdvancedSnapshot> {
    let mut keys = HashSet::new();
    let refs = sequence_references(reader, saved.history, &mut keys).await?;
    let reused = earlier
        .log
        .items()
        .iter()
        .zip(&refs)
        .take_while(|(k, r)| k.key() == r.key())
        .count()
        .min(earlier.history.len());
    earlier.log.truncate(reused);
    let added = if reused == 0 {
        refs
    } else {
        refs[reused..].to_vec()
    };
    let decoded = added.len();
    let payloads = if added.is_empty() {
        Vec::new()
    } else {
        reader.take_payloads(added).await?
    };
    let keep = earlier.log.len();
    let mut entries = Vec::with_capacity(payloads.len());
    for payload in payloads {
        earlier.log.push(payload.reference())?;
        entries.push(payload.decode::<ResponseItem>()?);
    }
    earlier.log.release();
    let history = if keep == 0 {
        ResponseHistory::loaded(entries)
    } else {
        earlier.history.extended_loaded(keep, entries)
    };
    let (prefix, prefix_references) = match saved.prefix {
        None => (None, None),
        Some(seq) => {
            let refs = sequence_references(reader, seq, &mut keys).await?;
            match (earlier.prefix, earlier.prefix_references) {
                (Some(items), Some(kept))
                    if kept.len() == refs.len()
                        && kept.iter().zip(&refs).all(|(l, r)| l.key() == r.key()) =>
                {
                    (Some(items), Some(refs))
                }
                _ => {
                    let items = if refs.is_empty() {
                        Vec::new()
                    } else {
                        reader
                            .load_payloads(refs.clone())
                            .await?
                            .iter()
                            .map(EncodedPayload::decode)
                            .collect::<Result<Vec<_>>>()?
                    };
                    (Some(Arc::from(items)), Some(refs))
                }
            }
        }
    };
    Ok(AdvancedSnapshot {
        hydrated: HydratedSnapshot {
            snapshot: saved.head.with_context(history, prefix),
            history: earlier.log,
            prefix: prefix_references,
        },
        keys,
        reused,
        decoded,
    })
}

#[derive(Default)]
pub(crate) struct ContinuationCache {
    history: ResponseHistory,
    history_log: SequenceLog,
    prefix: Arc<[ResponseItem]>,
    prefix_log: SequenceLog,
    prefix_pooled: bool,
}

impl ContinuationCache {
    pub(crate) fn committed(&mut self) {
        self.history_log.release();
        self.prefix_log.release();
    }

    pub(crate) fn unpooled_prefix(
        &mut self,
        prefix: &Arc<[ResponseItem]>,
    ) -> Result<Vec<EncodedPayload>> {
        self.sync_prefix(prefix)?;
        Ok(if self.prefix_pooled {
            Vec::new()
        } else {
            self.prefix_log.frontier().cloned().collect()
        })
    }

    pub(crate) fn prefix_pooled(&mut self) {
        self.prefix_pooled = true;
        self.prefix_log.release();
    }

    fn sync_history(&mut self, history: &ResponseHistory) -> Result<()> {
        let unchanged = self
            .history
            .shared_prefix_len(history)
            .min(self.history_log.len());
        self.history_log.sync(
            unchanged,
            history.iter_from(unchanged).map(EncodedPayload::encode),
        )?;
        self.history = history.clone();
        Ok(())
    }

    fn sync_prefix(&mut self, prefix: &Arc<[ResponseItem]>) -> Result<()> {
        static LAST: nanocode_sync::SwapOption<(Arc<[ResponseItem]>, Vec<EncodedPayload>)> =
            nanocode_sync::SwapOption::const_empty();
        if !Arc::ptr_eq(&self.prefix, prefix) || self.prefix_log.len() != prefix.len() {
            let shared = crate::client::responses::shared_prefix_records(prefix);
            let encoded = match (
                shared,
                LAST.load_full().filter(|l| Arc::ptr_eq(&l.0, prefix)),
            ) {
                (Some(records), _) => records
                    .into_iter()
                    .map(EncodedPayload::from_record)
                    .collect::<Result<Vec<_>>>()?,
                (None, Some(last)) => last.1.clone(),
                (None, None) => {
                    let encoded = prefix
                        .iter()
                        .map(EncodedPayload::encode)
                        .collect::<Result<Vec<_>>>()?;
                    LAST.store(Some(Arc::new((Arc::clone(prefix), encoded.clone()))));
                    encoded
                }
            };
            self.prefix_log.sync(0, encoded.into_iter().map(Ok))?;
            self.prefix = Arc::clone(prefix);
            self.prefix_pooled = false;
        }
        Ok(())
    }

    fn finish<T: Serialize>(&self, value: &T, with_prefix: bool) -> Result<EncodedPayload> {
        let mut children: Vec<_> = self.history_log.frontier().cloned().collect();
        if with_prefix {
            children.extend(self.prefix_log.frontier().cloned());
        }
        Ok(EncodedPayload::encode(value)?.with_payloads(children))
    }

    fn snapshot_payload(
        &mut self,
        head: SessionSnapshotHead,
        history: &ResponseHistory,
        prefix: Option<&Arc<[ResponseItem]>>,
    ) -> Result<EncodedPayload> {
        self.sync_history(history)?;
        if let Some(p) = prefix {
            self.sync_prefix(p)?;
        }
        let saved = Snapshot {
            head,
            history: self.history_log.sequence(),
            prefix: prefix.map(|_| self.prefix_log.sequence()),
        };
        self.finish(&saved, prefix.is_some())
    }
}

pub(crate) fn prepare_cached_snapshot(
    snap: SessionSnapshot,
    cache: &mut ContinuationCache,
) -> Result<EncodedPayload> {
    let (head, history, prefix) = snap.into_context_parts();
    cache.snapshot_payload(head, &history, prefix.as_ref())
}

pub(crate) fn prepare_cached_completion(
    snap: SessionSnapshot,
    output: &ExecutionOutput,
    cache: &mut ContinuationCache,
) -> Result<(EncodedPayload, Box<RawValue>)> {
    let (head, history, prefix) = snap.into_context_parts();
    let stored = completion_output(&history, output)?;
    Ok((
        cache.snapshot_payload(head, &history, prefix.as_ref())?,
        stored,
    ))
}

pub(crate) fn prepare_cached_continuation(
    state_json: String,
    history: &ResponseHistory,
    prefix: &Arc<[ResponseItem]>,
    cache: &mut ContinuationCache,
) -> Result<EncodedPayload> {
    cache.sync_history(history)?;
    cache.sync_prefix(prefix)?;
    let state = RawValue::from_string(state_json).map_err(Error::InvalidPayload)?;
    cache.finish(
        &Continuation {
            state,
            history: cache.history_log.sequence(),
            prefix: cache.prefix_log.sequence(),
        },
        true,
    )
}

pub(crate) async fn load_continuation(
    reader: PayloadReader<'_>,
    payload: EncodedPayload,
) -> Result<(ExecutionContinuation, HashSet<String>)> {
    let value: Continuation = payload.decode()?;
    let mut keys = HashSet::new();
    let cont = ExecutionContinuation {
        state_json: value.state.get().to_owned(),
        history: load_sequence(reader, value.history, &mut keys).await?,
        prefix: load_sequence(reader, value.prefix, &mut keys).await?,
    };
    Ok((cont, keys))
}

pub(crate) async fn continuation_history(
    reader: PayloadReader<'_>,
    mut cont: Value,
) -> Result<Vec<Value>> {
    let history = cont
        .as_object_mut()
        .and_then(|m| m.remove("history"))
        .unwrap_or(Value::Null);
    load_sequence(
        reader,
        serde_json::from_value(history).map_err(Error::InvalidPayload)?,
        &mut HashSet::new(),
    )
    .await
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Snapshot {
    head: SessionSnapshotHead,
    history: Sequence,
    prefix: Option<Sequence>,
}

pub(crate) fn prepare_snapshot(
    value: SessionSnapshot,
    known: &HashSet<String>,
) -> Result<Prepared> {
    let (head, history, prefix) = value.into_context_parts();
    let mut writer = PagedWriter::new(known);
    let history = writer.sequence_iter(&history)?;
    let prefix = prefix
        .as_deref()
        .map(|items| writer.sequence(items))
        .transpose()?;
    writer.finish(&Snapshot {
        head,
        history,
        prefix,
    })
}

pub(crate) async fn restore_cached_snapshot(
    reader: PayloadReader<'_>,
    saved: Snapshot,
    cache: &mut ContinuationCache,
) -> Result<SessionSnapshot> {
    let prefix_references = (!cache.prefix.is_empty()
        && cache.prefix_log.len() == cache.prefix.len())
    .then(|| cache.prefix_log.items().to_vec());
    let earlier = Earlier {
        history: std::mem::take(&mut cache.history),
        log: std::mem::take(&mut cache.history_log),
        prefix: prefix_references
            .as_ref()
            .map(|_| Arc::clone(&cache.prefix)),
        prefix_references,
    };
    let adv = advance_parts(reader, saved, earlier).await?;
    let snap = adv.hydrated.snapshot;
    cache.history = snap.shared_history().clone();
    cache.history_log = adv.hydrated.history;
    Ok(snap)
}

pub(crate) fn preloaded_snapshot(
    cp: Checkpoint,
    records: Option<Arc<HashSet<String>>>,
    hydrated: Option<Hydrated>,
    key: &str,
) -> Option<(SessionSnapshot, HashSet<String>, ContinuationCache)> {
    let hydrated = hydrated.or_else(|| cp.hydrated().cloned());
    let value = match cp {
        Checkpoint::Value(v) => Some(v),
        Checkpoint::Typed { .. } => None,
    };
    let (snap, cache) = match hydrated.and_then(Hydrated::take::<HydratedSnapshot>) {
        Some(h) => h.into_resumed(),
        None => (
            SessionSnapshot::deserialize(value?).ok()?,
            ContinuationCache::default(),
        ),
    };
    if let Some(records) = records {
        return Some((snap, Arc::unwrap_or_clone(records), cache));
    }
    let (head, history, prefix) = snap.into_context_parts();
    let known = HashSet::new();
    let mut writer = PagedWriter::new(&known);
    let saved = Snapshot {
        history: writer.sequence_iter(&history).ok()?,
        prefix: prefix
            .as_ref()
            .map(|i| writer.sequence(i))
            .transpose()
            .ok()?,
        head,
    };
    let prepared = writer.finish(&saved).ok()?;
    prepared.payload.matches_key(key).then(|| {
        (
            saved.head.with_context(history, prefix),
            prepared.keys,
            cache,
        )
    })
}

pub(crate) async fn load_resumed(
    reader: PayloadReader<'_>,
    saved: Snapshot,
) -> Result<(SessionSnapshot, HashSet<String>, ContinuationCache)> {
    let (hydrated, keys) = load_hydrated_with_keys(reader, saved).await?;
    let (snap, cache) = hydrated.into_resumed();
    Ok((snap, keys, cache))
}

pub(crate) async fn load_hydrated_with_keys(
    reader: PayloadReader<'_>,
    saved: Snapshot,
) -> Result<(HydratedSnapshot, HashSet<String>)> {
    let adv = advance_parts(reader, saved, Earlier::default()).await?;
    Ok((adv.hydrated, adv.keys))
}

pub trait DurableSessionExt {
    fn agent_snapshot(&self) -> impl Future<Output = Result<Option<SessionSnapshot>>>;

    fn agent_continuation(
        &self,
        operation_id: &str,
    ) -> impl Future<Output = Result<Option<ExecutionContinuation>>>;
}

impl DurableSessionExt for DurableSession {
    async fn agent_snapshot(&self) -> Result<Option<SessionSnapshot>> {
        match self.latest_checkpoint().await? {
            Some(payload) => Ok(Some(
                load_hydrated_with_keys(self.into(), payload.decode()?)
                    .await?
                    .0
                    .snapshot,
            )),
            None => Ok(None),
        }
    }

    async fn agent_continuation(
        &self,
        operation_id: &str,
    ) -> Result<Option<ExecutionContinuation>> {
        let state = self.state().await?;
        let Some(reference) = state
            .operation(operation_id)
            .and_then(|o| o.continuation.as_ref())
        else {
            return Ok(None);
        };
        let payload = self.resolve(reference).await?;
        Ok(Some(load_continuation(self.into(), payload).await?.0))
    }
}
