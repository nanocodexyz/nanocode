use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use nanocode_durability_core::{
    BlockRef, Decision, EffectResult, Fact, FactHistory, FactToolOutcome, FactTranscriptItem,
    FactTurn, FactTurnStatus, Input, InputKind, Intent, IntentTarget, Marker, ModelOut,
    Outcome as FactOutcome, OwnedFact, StoreError, TurnStatus, pending_after,
};
use nanocode_gatelog::{
    Block, ChunkKey, ChunkRow, ClientId, Content, Cursor, Entry, GateStore, Hash, InputClass, Key,
    Kind, LiveContext, Outcome, Session, Status, Turn, ValueKind, chunk_body, into_chunk_body,
};
use nanocode_sync::AtomMap;
use nanocode_tool_host::effects::Recovered;
use nanocode_workspace_fs::Digest as WorkspaceDigest;
use serde_json::value::RawValue;

use crate::compact::client;
use crate::effects::Tools;
use crate::extract::{Decided, Extract, Summarized, used};
use crate::facts::FactState;
use crate::input::unframed;
use crate::sim::{Mutation, mutated};
use crate::turns::{TurnCursor, TurnFact};
use crate::waypoints::{Ungated, Waypoint, Waypoints};
use crate::writer::{ChunkVec, GateSession, GatesError};

const MILLIS_BYTES: usize = std::mem::size_of::<u64>();
const INTERRUPTED: &str = "the turn was interrupted";
const PENDING: &str = "pending";

pub const UNKNOWN_OUTCOME: &str = "Tool execution interrupted by a host crash; outcome unknown. Do not assume it did not run or automatically repeat it.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unresolved {
    pub seq: u64,
    pub call: u64,
    pub block: u64,
    pub key: Key,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recovery {
    Recovered { status: Status, bytes: Vec<u8> },
    NotDispatched,
    Unknown,
}

pub(crate) fn model_out<V>(turn: String, response: V) -> Fact<V, Box<RawValue>> {
    Fact::ModelOut(ModelOut {
        turn,
        response,
        content: None,
        duration_ns: None,
        attempt: None,
        time_to_first_event_ns: None,
        time_to_first_output_ns: None,
        replayed: false,
    })
}

#[cfg(not(target_family = "wasm"))]
fn try_parallel_map<T: Send, U: Send>(
    items: Vec<T>,
    work: impl Fn(T) -> U + Sync,
) -> Result<Vec<U>, Vec<T>> {
    if items.len() < 16 {
        return Err(items);
    }
    let workers = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .min(8)
        .min(items.len());
    if workers <= 1 {
        return Err(items);
    }
    let total = items.len();
    let mut buckets: Vec<Vec<T>> = (0..workers)
        .map(|_| Vec::with_capacity(total.div_ceil(workers)))
        .collect();
    for (pos, item) in items.into_iter().enumerate() {
        buckets[pos % workers].push(item);
    }
    let mut out = Vec::with_capacity(total);
    std::thread::scope(|scope| {
        let handles: Vec<_> = buckets
            .into_iter()
            .filter(|bucket| !bucket.is_empty())
            .map(|bucket| {
                let work = &work;
                scope.spawn(move || bucket.into_iter().map(work).collect::<Vec<_>>())
            })
            .collect();
        for handle in handles {
            out.extend(handle.join().expect("gate worker panicked"));
        }
    });
    Ok(out)
}

impl GateSession {
    pub fn unresolved(&self) -> Result<Vec<Unresolved>, GatesError> {
        let writer = self.writer()?;
        let Turn::Reconciling { seq, unresolved } = writer.turn() else {
            return Ok(Vec::new());
        };
        Ok(unresolved
            .iter()
            .filter_map(|&(call, block)| {
                writer.recovery_key(call, block).map(|key| Unresolved {
                    seq: *seq,
                    call,
                    block,
                    key,
                })
            })
            .collect())
    }

    pub fn recovered(&mut self, open: Unresolved, recovery: Recovery) -> Result<bool, GatesError> {
        let (status, bytes) = match recovery {
            Recovery::Recovered { status, bytes } => (status, bytes),
            Recovery::NotDispatched => return Ok(true),
            Recovery::Unknown => (Status::Unknown, UNKNOWN_OUTCOME.as_bytes().to_vec()),
        };
        self.result(open.call, open.block, status, &bytes)?;
        Ok(false)
    }
}

pub(crate) struct Walk {
    base: u64,
    made: u64,
    reach: u64,
    state: FactState,
    started: Option<String>,
    ran: bool,
    ungated: BTreeMap<(u64, u64), Intent<Box<RawValue>>>,
    summarized: Option<Summarized>,
    pending_cost: Option<f64>,
    cursor: Cursor,
    ahead: Cursor,
}

impl Walk {
    pub(crate) fn new(base: u64) -> Self {
        Self {
            base,
            made: 0,
            reach: base,
            state: FactState::default(),
            started: None,
            ran: false,
            ungated: BTreeMap::new(),
            summarized: None,
            pending_cost: None,
            cursor: Cursor::default(),
            ahead: Cursor::default(),
        }
    }

    pub(crate) fn resumed(base: u64, waypoint: &Waypoint) -> Self {
        assert!(waypoint.seq >= base, "a waypoint lies past its walk's base");
        assert!(
            waypoint.reach >= waypoint.seq,
            "a waypoint reaches at least its own fact"
        );
        Self {
            made: waypoint.seq - base,
            reach: waypoint.reach,
            ungated: waypoint.ungated.iter().cloned().collect(),
            ..Self::new(base)
        }
    }

    pub(crate) const fn seq(&self) -> u64 {
        self.base + self.made
    }

    pub(crate) const fn cursor(&mut self) -> &mut Cursor {
        &mut self.cursor
    }

    fn push(&mut self, out: &mut Vec<OwnedFact<Box<RawValue>>>, fact: OwnedFact<Box<RawValue>>) {
        self.made += 1;
        let named = match &fact {
            Fact::Marker(Marker::Status {
                status: TurnStatus::Finished { last, .. },
                ..
            }) => *last,
            _ => 0,
        };
        self.reach = self.reach.max(self.seq()).max(named);
        out.push(fact);
    }

    fn apply_settlement(&mut self, value: &RawValue, extract: &dyn Extract) {
        if let Some(id) = extract.settled_call(value)
            && let Some(at) = self.state.uses.get(&id).copied()
        {
            self.ungated.remove(&at);
            self.state.resulted.insert(at);
        }
        if extract.clears_round(value) {
            self.ungated.clear();
            self.state.clear_latest_round();
        }
    }

    pub(crate) fn summarize(&mut self, out: &mut Vec<OwnedFact<Box<RawValue>>>) {
        if let Some(summary) = self.summarized.take() {
            let turn = self.state.turn.clone();
            self.push(out, Fact::Decision(Decision::Backend(summary.decision)));
            self.push(out, model_out(turn, summary.response));
        }
    }

    fn settled(&self) -> bool {
        self.summarized.is_none() && self.started.is_none() && self.state.between_turns()
    }

    fn ungated(&self) -> Ungated {
        self.ungated
            .iter()
            .map(|(at, intent)| (*at, intent.clone()))
            .collect()
    }
}

fn gated_at(live: &LiveContext, index: usize, ahead: &mut Cursor) -> bool {
    let Some(output) = live.get(index, ahead) else {
        return false;
    };
    assert!(
        matches!(output.entry, Entry::Output { .. }),
        "only a model output is gated"
    );
    let gates = live.gates();
    let mut next = index + 1;
    for gate in gates.iter().skip(gates.partition_point(output.at.seq)) {
        while let Some(later) = live.get(next, ahead).filter(|l| l.at.seq <= gate.seq) {
            if matches!(later.entry, Entry::Output { .. }) {
                return false;
            }
            next += 1;
        }
        if gate.kind == Kind::Effect && gate.turn == output.turn {
            return true;
        }
    }
    false
}

fn starts(input: &Input<Box<RawValue>>, started: Option<&str>, ran: bool) -> bool {
    match input.kind {
        InputKind::Prompt => true,
        InputKind::Harness => {
            !ran && started.is_some_and(|started| started != input.turn)
                && !mutated(Mutation::CloseByPrompt)
        }
        _ => false,
    }
}

fn closed(
    turn: String,
    outcome: Outcome,
    last: u64,
    cost_usd: Option<f64>,
) -> OwnedFact<Box<RawValue>> {
    let finished = |outcome| TurnStatus::Finished {
        last,
        outcome,
        result: RawValue::NULL.to_owned(),
        cost_usd,
    };
    let status = match outcome {
        Outcome::Completed => finished(FactOutcome::Completed),
        Outcome::Failed => finished(FactOutcome::Failed),
        Outcome::Cancelled => finished(FactOutcome::Cancelled),
        Outcome::Interrupted => TurnStatus::Interrupted {
            note: INTERRUPTED.to_owned(),
        },
    };
    Fact::Marker(Marker::Status { turn, status })
}

fn json(bytes: &[u8]) -> Result<Box<RawValue>, GatesError> {
    let text = std::str::from_utf8(bytes).map_err(|error| GatesError::Facts(error.to_string()))?;
    RawValue::from_string(text.to_owned()).map_err(|error| GatesError::Facts(error.to_string()))
}

impl GateSession {
    #[inline(never)]
    pub(crate) fn plain_chunks<'a>(
        &'a self,
        hashes: &'a [Hash],
    ) -> crate::GateFuture<'a, Result<Vec<ChunkRow>, GatesError>> {
        Box::pin(self.plain_chunks_inner(hashes))
    }

    async fn plain_chunks_inner(&self, hashes: &[Hash]) -> Result<Vec<ChunkRow>, GatesError> {
        let writer = self.writer()?;
        let (live, pending) = (writer.live(), writer.pending_chunks());
        let mut out = Vec::with_capacity(hashes.len());
        let mut keys = Vec::new();
        for hash in hashes {
            if let Some(row) = pending.iter().find(|row| row.hash == *hash) {
                out.push(row.clone());
            } else if let Some((row, compressed)) = self.recent_chunk(hash) {
                let body = match compressed {
                    None => row.body.clone(),
                    Some(_) => chunk_body(row, *compressed)
                        .map_err(|error| GatesError::Facts(error.to_string()))?,
                };
                out.push(ChunkRow {
                    hash: row.hash,
                    body,
                });
            } else if let Some(key) = live.chunk(hash) {
                keys.push(key);
            } else {
                return Err(GatesError::Facts(
                    "a chunk is outside the live context".to_owned(),
                ));
            }
        }
        if !keys.is_empty() {
            let mut bodies = ChunkVec(Vec::new());
            self.chunks(&keys, &mut bodies).await?;
            let live = self.live()?;
            for (key, body) in bodies.0 {
                let row = ChunkRow {
                    hash: key.hash,
                    body,
                };
                let body = chunk_body(&row, live.compressed(key.seq))
                    .map_err(|error| GatesError::Facts(error.to_string()))?;
                out.push(ChunkRow {
                    hash: key.hash,
                    body,
                });
            }
        }
        Ok(out)
    }

    fn inline_bytes<'a>(&'a self, content: &'a Content) -> Result<Option<&'a [u8]>, GatesError> {
        match self.live()?.resolve(content) {
            Cow::Borrowed(Content::Inline(bytes)) => Ok(Some(bytes.as_slice())),
            Cow::Borrowed(Content::Chunks { chunks, .. }) if chunks.len() == 1 => {
                Ok(self.decoded_chunks.get(&chunks[0].hash).map(Vec::as_slice))
            }
            _ => Ok(None),
        }
    }

    async fn read_content<'a>(&'a self, content: &'a Content) -> Result<Cow<'a, [u8]>, GatesError> {
        match self.inline_bytes(content)? {
            Some(bytes) => Ok(Cow::Borrowed(bytes)),
            None => Ok(Cow::Owned(self.bytes(content).await?)),
        }
    }

    #[inline(never)]
    pub fn bytes<'a>(
        &'a self,
        content: &'a Content,
    ) -> crate::GateFuture<'a, Result<Vec<u8>, GatesError>> {
        Box::pin(self.bytes_inner(content))
    }

    async fn bytes_inner(&self, content: &Content) -> Result<Vec<u8>, GatesError> {
        match &*self.live()?.resolve(content) {
            Content::Inline(bytes) => Ok(bytes.clone()),
            Content::Chunks { chunks, .. } => {
                if !self.decoded_chunks.is_empty()
                    && chunks
                        .iter()
                        .all(|chunk| self.decoded_chunks.contains_key(&chunk.hash))
                {
                    if chunks.len() == 1 {
                        return Ok(self.decoded_chunks[&chunks[0].hash].clone());
                    }
                    let total = chunks
                        .iter()
                        .map(|c| self.decoded_chunks[&c.hash].len())
                        .sum();
                    let mut bytes = Vec::with_capacity(total);
                    for chunk in chunks {
                        bytes.extend_from_slice(&self.decoded_chunks[&chunk.hash]);
                    }
                    return Ok(bytes);
                }
                let hashes: Vec<Hash> = chunks.iter().map(|chunk| chunk.hash).collect();
                let rows = self.plain_chunks(&hashes).await?;
                let mut bytes = Vec::new();
                for chunk in chunks {
                    let row = rows
                        .iter()
                        .find(|row| row.hash == chunk.hash)
                        .ok_or_else(|| GatesError::Facts("a chunk row is missing".to_owned()))?;
                    bytes.extend_from_slice(&row.body);
                }
                Ok(bytes)
            }
            Content::Same { .. } => Err(GatesError::Facts(
                "a repeated content names no inline content".to_owned(),
            )),
            Content::Workspace {
                hash, len, path, ..
            } => {
                let workspace = self.workspace.as_ref().ok_or_else(|| {
                    GatesError::Facts("a workspace view needs the workspace to rebuild".to_owned())
                })?;
                let digest = crate::sim::viewed(&**workspace, path, WorkspaceDigest(*hash));
                let blob = workspace
                    .store()
                    .blob(&digest)
                    .await
                    .map_err(|failure| GatesError::Facts(failure.to_string()))?;
                let bytes = blob.bytes().to_vec();
                if !mutated(Mutation::ViewUnverified)
                    && (bytes.len() as u64 != *len || WorkspaceDigest::of(&bytes) != digest)
                {
                    return Err(GatesError::Facts(
                        "a workspace view does not match its hash and length".to_owned(),
                    ));
                }
                Ok(bytes)
            }
        }
    }

    fn tool_use(&self, call: u64, block: u64, extract: &dyn Extract) -> Option<(String, String)> {
        let live = self.live().ok()?;
        let turn = live.gates().last()?.turn;
        live.recent()
            .iter()
            .rev()
            .filter(|live| live.turn == turn)
            .find_map(|live| match &live.entry {
                Entry::Output {
                    call: known,
                    blocks,
                } if *known == call => {
                    let used = used(extract, blocks, usize::try_from(block).ok()?)?;
                    Some((used.id, used.tool))
                }
                _ => None,
            })
    }

    async fn reconcile(
        &mut self,
        extract: &dyn Extract,
        tools: &dyn Tools,
        keys: &AtomMap<String, Key>,
    ) -> Result<(), GatesError> {
        self.reconcile_settled(extract).await?;
        let unresolved = self.unresolved()?;
        let replayable = if unresolved.is_empty() {
            HashSet::new()
        } else {
            self.replayable().await?
        };
        for open in unresolved {
            let unknown = extract
                .failed(UNKNOWN_OUTCOME)
                .and_then(|json| extract.result(&json))
                .map(|(_, bytes)| Recovery::Recovered {
                    status: Status::Unknown,
                    bytes,
                })
                .map_err(GatesError::Facts)?;
            let Some((id, tool)) = self.tool_use(open.call, open.block, extract) else {
                self.recovered(open, unknown)?;
                continue;
            };
            let recovery = if mutated(Mutation::RecoverSkipped) {
                unknown
            } else if crate::cells::CELL_TOOLS.contains(&tool.as_str())
                && replayable.contains(&id)
                && !mutated(Mutation::CellsUnreplayed)
            {
                Recovery::NotDispatched
            } else if tools.effect(&tool).needs_row() {
                match tools.recover(&tool, &open.key).await {
                    Ok(Recovered::Output(output)) => extract
                        .recovered(&output)
                        .and_then(|json| extract.result(&json).ok())
                        .map_or(unknown, |(status, bytes)| Recovery::Recovered {
                            status,
                            bytes,
                        }),
                    Ok(Recovered::NotDispatched) => Recovery::NotDispatched,
                    Ok(Recovered::Unknown) | Err(_) => unknown,
                }
            } else {
                Recovery::NotDispatched
            };
            let recovery = match recovery {
                Recovery::Recovered {
                    status: Status::Unknown,
                    ..
                } if mutated(Mutation::RedispatchOnResume) => Recovery::NotDispatched,
                recovery => recovery,
            };
            if self.recovered(open, recovery)? {
                keys.insert(id, open.key);
            }
        }
        Ok(())
    }

    pub async fn read_facts(
        &mut self,
        extract: &dyn Extract,
        tools: &dyn Tools,
    ) -> Result<Option<Vec<OwnedFact<Box<RawValue>>>>, GatesError> {
        if !self.unresolved()?.is_empty() {
            return Ok(None);
        }
        self.rebuild(0, extract, tools, &AtomMap::new())
            .await
            .map(|(facts, _)| Some(facts))
    }

    pub(crate) async fn turn_facts(
        &self,
        entries: usize,
        extract: &dyn Extract,
        each: &mut (dyn FnMut(TurnFact<'_>) -> Result<(), GatesError> + Send),
    ) -> Result<(), GatesError> {
        let mut cursor = TurnCursor::default();
        self.turn_facts_between(&mut cursor, 0, entries, extract, each)
            .await
    }

    pub(crate) async fn turn_facts_between(
        &self,
        cursor: &mut TurnCursor,
        from: usize,
        to: usize,
        extract: &dyn Extract,
        each: &mut (dyn FnMut(TurnFact<'_>) -> Result<(), GatesError> + Send),
    ) -> Result<(), GatesError> {
        let live = self.writer()?.live();
        let held = live.len();
        if to > held || from > to {
            return Err(GatesError::Facts(format!(
                "a turn walk over live entries {from}..{to} passes the {held} the live context holds"
            )));
        }
        let origin = crate::events::Origin::of(live);
        if from == 0 {
            for (index, entry) in live.iter().take(to).enumerate() {
                self.turn_fact(cursor, origin.entry(index), &entry.entry, extract, each)
                    .await?;
            }
            return Ok(());
        }
        let mut at = Cursor::default();
        for index in from..to {
            let entry = live.get(index, &mut at).ok_or_else(|| {
                GatesError::Facts(format!("the live context holds no entry {index}"))
            })?;
            self.turn_fact(cursor, origin.entry(index), &entry.entry, extract, each)
                .await?;
        }
        Ok(())
    }

    #[inline(never)]
    fn turn_fact<'a>(
        &'a self,
        cursor: &'a mut TurnCursor,
        at: u64,
        entry: &'a Entry,
        extract: &'a dyn Extract,
        each: &'a mut (dyn FnMut(TurnFact<'_>) -> Result<(), GatesError> + Send),
    ) -> crate::GateFuture<'a, Result<(), GatesError>> {
        Box::pin(async move {
            if cursor.summarized
                && !matches!(
                    entry,
                    Entry::Seen(_) | Entry::Value { .. } | Entry::Close(_)
                )
                && !client(entry)
            {
                return Ok(());
            }
            match entry {
                Entry::Input { class, content, .. } => {
                    let bytes = self.read_content(content).await?;
                    let (mut input, _) = unframed(*class, &bytes).map_err(GatesError::Facts)?;
                    input.first.get_or_insert(at * crate::EVENT_SLOTS);
                    cursor.turn.clone_from(&input.turn);
                    if input.kind == InputKind::Prompt {
                        cursor.started = Some(input.turn.clone());
                    }
                    each(TurnFact::Fact(&crate::facts::inlined(Fact::Input(input))))?;
                }
                Entry::Summary(content) => {
                    let bytes = self.read_content(content).await?;
                    extract.summary(&bytes).map_err(GatesError::Facts)?;
                    cursor.summarized = true;
                }
                Entry::Close(outcome) => {
                    let closing = cursor
                        .started
                        .take()
                        .unwrap_or_else(|| std::mem::take(&mut cursor.turn));
                    each(TurnFact::Fact(&crate::facts::inlined(closed(
                        closing, *outcome, 0, None,
                    ))))?;
                    cursor.turn.clear();
                }
                Entry::Seen(_) => cursor.summarized = false,
                Entry::Output { blocks, .. } if !mutated(Mutation::TurnOutputSkipped) => {
                    each(TurnFact::Output {
                        turn: &cursor.turn,
                        blocks,
                    })?;
                }
                _ => {}
            }
            Ok(())
        })
    }

    pub(crate) async fn rebuild(
        &mut self,
        base: u64,
        extract: &dyn Extract,
        tools: &dyn Tools,
        keys: &AtomMap<String, Key>,
    ) -> Result<(Vec<OwnedFact<Box<RawValue>>>, Waypoints), GatesError> {
        self.reconcile(extract, tools, keys).await?;
        let writer = self.writer()?;
        let count = writer.live().len() + writer.pending().len();
        let (facts, state, waypoints) = self.rebuild_entries(base, count, extract, tools).await?;
        self.facts = state;
        Ok((facts, waypoints))
    }

    pub(crate) async fn rebuild_prefix(
        &mut self,
        base: u64,
        entries: usize,
        extract: &dyn Extract,
        tools: &dyn Tools,
    ) -> Result<Vec<OwnedFact<Box<RawValue>>>, GatesError> {
        self.rebuild_entries(base, entries, extract, tools)
            .await
            .map(|(facts, _, _)| facts)
    }

    pub(crate) async fn walked_from(
        &mut self,
        base: u64,
        from: usize,
        state: FactState,
        count: usize,
        extract: &dyn Extract,
        tools: &dyn Tools,
    ) -> Result<(Vec<OwnedFact<Box<RawValue>>>, FactState), GatesError> {
        let mut walk = Walk {
            state,
            ..Walk::new(base)
        };
        let track_outputs = self.workspace.is_some();
        let last_close = self.writer()?.live().last_close().map(|(index, _)| index);
        let mut facts = Vec::new();
        for index in from..count {
            let keep_reads = track_outputs && last_close.is_none_or(|close| index > close);
            self.walked(
                &mut walk, index, keep_reads, extract, tools, None, &mut facts,
            )
            .await?;
        }
        walk.summarize(&mut facts);
        Ok((facts, walk.state))
    }

    pub(crate) async fn decoded(
        &mut self,
        from: usize,
        to: usize,
    ) -> Result<Vec<Hash>, GatesError> {
        let missing_keys = {
            let writer = self.writer()?;
            let (live, pending_chunks) = (writer.live(), writer.pending_chunks());
            let held = live.len();
            let (mut missing, mut seen, mut scan) = (Vec::new(), HashSet::new(), Cursor::default());
            for index in from..to {
                let held_entry;
                let entry = match live.get(index, &mut scan) {
                    Some(found) => {
                        held_entry = found;
                        &held_entry.entry
                    }
                    None => &writer.pending()[index - held],
                };
                let content = match entry {
                    Entry::Input { content, .. }
                    | Entry::Result { content, .. }
                    | Entry::Summary(content) => content,
                    _ => continue,
                };
                if let Content::Chunks { chunks, .. } = &*live.resolve(content) {
                    for chunk in chunks {
                        if self.decoded_chunks.contains_key(&chunk.hash)
                            || pending_chunks.iter().any(|row| row.hash == chunk.hash)
                            || self.recent_chunk(&chunk.hash).is_some()
                            || !seen.insert(chunk.hash)
                        {
                            continue;
                        }
                        if let Some(key) = live.chunk(&chunk.hash) {
                            missing.push(key);
                        }
                    }
                }
            }
            missing
        };
        if !missing_keys.is_empty() {
            let mut bodies = ChunkVec(Vec::new());
            self.chunks(&missing_keys, &mut bodies).await?;
            let decoded = decompress_chunks(bodies.0, self.live()?)?;
            let hashes = decoded.keys().copied().collect();
            self.decoded_chunks.extend(decoded);
            return Ok(hashes);
        }
        Ok(Vec::new())
    }

    async fn rebuild_entries(
        &mut self,
        base: u64,
        count: usize,
        extract: &dyn Extract,
        tools: &dyn Tools,
    ) -> Result<(Vec<OwnedFact<Box<RawValue>>>, FactState, Waypoints), GatesError> {
        let writer = self.writer()?;
        let held = writer.live().len();
        let last_close = (held..count)
            .rev()
            .find(|&index| matches!(writer.pending()[index - held], Entry::Close(_)))
            .or_else(|| match writer.live().last_close() {
                Some((index, _)) if index < count => Some(index),
                Some(_) => writer
                    .live()
                    .iter()
                    .take(count)
                    .enumerate()
                    .filter(|(_, live)| matches!(live.entry, Entry::Close(_)))
                    .map(|(index, _)| index)
                    .last(),
                None => None,
            });
        self.decoded(0, count).await?;
        let mut predecoded_outputs: Vec<Option<Result<Box<RawValue>, String>>> = Vec::new();
        #[cfg(not(target_family = "wasm"))]
        if count >= 32 {
            enum PredecodeWork<'a> {
                Output(usize, Cow<'a, [Block]>),
                Result(usize, Status, &'a [u8]),
            }
            let writer = self.writer()?;
            let live = writer.live();
            let mut work: Vec<PredecodeWork<'_>> = Vec::new();
            let mut scan = Cursor::default();
            let decoded = &self.decoded_chunks;
            for index in 0..count {
                match live.get(index, &mut scan) {
                    Some(Cow::Owned(found)) => match found.entry {
                        Entry::Output { blocks, .. } => {
                            work.push(PredecodeWork::Output(index, Cow::Owned(blocks)));
                        }
                        Entry::Result {
                            status, content, ..
                        } => {
                            if !matches!(content, Content::Workspace { .. })
                                && let Content::Chunks { chunks, .. } = &*live.resolve(&content)
                                && chunks.len() == 1
                                && let Some(body) = decoded.get(&chunks[0].hash)
                            {
                                work.push(PredecodeWork::Result(index, status, body.as_slice()));
                            }
                        }
                        _ => {}
                    },
                    other => {
                        let entry = match other {
                            Some(Cow::Borrowed(found)) => &found.entry,
                            _ => &writer.pending()[index - held],
                        };
                        match entry {
                            Entry::Output { blocks, .. } => {
                                work.push(PredecodeWork::Output(index, Cow::Borrowed(blocks)));
                            }
                            Entry::Result {
                                status, content, ..
                            } => {
                                if !matches!(content, Content::Workspace { .. })
                                    && let Content::Chunks { chunks, .. } = &*live.resolve(content)
                                    && chunks.len() == 1
                                    && let Some(body) = decoded.get(&chunks[0].hash)
                                {
                                    work.push(PredecodeWork::Result(
                                        index,
                                        *status,
                                        body.as_slice(),
                                    ));
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            if let Ok(done) = try_parallel_map(work, |item| match item {
                PredecodeWork::Output(index, blocks) => (index, extract.response(&blocks)),
                PredecodeWork::Result(index, status, bytes) => {
                    (index, extract.output(status, bytes))
                }
            }) {
                predecoded_outputs.resize_with(count, || None);
                for (index, output) in done {
                    predecoded_outputs[index] = Some(output);
                }
            }
        }
        let track_outputs = self.workspace.is_some();
        let mut walk = Walk::new(base);
        let mut waypoints = Waypoints::default();
        let mut facts: Vec<OwnedFact<Box<RawValue>>> = Vec::with_capacity(count);
        for index in 0..count {
            let keep_reads = track_outputs && last_close.is_none_or(|close| index > close);
            let made = facts.len();
            let predecoded = predecoded_outputs.get_mut(index).and_then(Option::take);
            let closed = self
                .walked(
                    &mut walk, index, keep_reads, extract, tools, predecoded, &mut facts,
                )
                .await?;
            for (seq, fact) in (base + made as u64 + 1..).zip(&facts[made..]) {
                waypoints.made(seq, fact);
            }
            if closed && index < held && walk.settled() {
                waypoints.passed(walk.seq(), walk.reach, index + 1, || walk.ungated());
            }
        }
        let made = facts.len();
        walk.summarize(&mut facts);
        for (seq, fact) in (base + made as u64 + 1..).zip(&facts[made..]) {
            waypoints.made(seq, fact);
        }
        assert_eq!(
            facts.len() as u64,
            walk.made,
            "a rebuild counts every fact it makes"
        );
        Ok((facts, walk.state, waypoints))
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn walked<'a>(
        &'a mut self,
        walk: &'a mut Walk,
        index: usize,
        keep_reads: bool,
        extract: &'a dyn Extract,
        tools: &'a dyn Tools,
        predecoded_output: Option<Result<Box<RawValue>, String>>,
        out: &'a mut Vec<OwnedFact<Box<RawValue>>>,
    ) -> crate::GateFuture<'a, Result<bool, GatesError>> {
        Box::pin(self.walked_inner(
            walk,
            index,
            keep_reads,
            extract,
            tools,
            predecoded_output,
            out,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn walked_inner(
        &mut self,
        walk: &mut Walk,
        index: usize,
        keep_reads: bool,
        extract: &dyn Extract,
        tools: &dyn Tools,
        predecoded_output: Option<Result<Box<RawValue>, String>>,
        out: &mut Vec<OwnedFact<Box<RawValue>>>,
    ) -> Result<bool, GatesError> {
        let writer = self.writer()?;
        let held = writer.live().len();
        let held_entry;
        let (live, entry) = match writer.live().get(index, &mut walk.cursor) {
            Some(found) => {
                held_entry = found;
                (true, &held_entry.entry)
            }
            None => (false, &writer.pending()[index - held]),
        };
        let keep_context_notice = matches!(
            entry,
            Entry::Value {
                what: ValueKind::ContextNotice,
                ..
            }
        ) && !mutated(Mutation::CompactionContextNoticeDropped);
        if walk.summarized.is_some()
            && !keep_context_notice
            && !matches!(
                entry,
                Entry::Seen(_)
                    | Entry::Value {
                        what: ValueKind::Time
                            | ValueKind::Id
                            | ValueKind::Route
                            | ValueKind::TurnCost,
                        ..
                    }
                    | Entry::Close(_)
            )
            && !client(entry)
        {
            return Ok(false);
        }
        match entry {
            Entry::Input { class, content, .. } => {
                let bytes = self.read_content(content).await?;
                let (input, keyed) = unframed(*class, &bytes).map_err(GatesError::Facts)?;
                walk.state.turn.clone_from(&input.turn);
                walk.state.unkeyed += u64::from(!keyed);
                if starts(&input, walk.started.as_deref(), walk.ran) {
                    walk.started = Some(input.turn.clone());
                    walk.ran = input.kind != InputKind::Prompt;
                } else if walk.started.as_deref() == Some(input.turn.as_str()) {
                    walk.ran |= input.kind == InputKind::Harness;
                }
                if input.kind == InputKind::Harness {
                    walk.apply_settlement(&input.value, extract);
                }
                walk.push(out, Fact::Input(input));
            }
            Entry::Output { call, blocks } => {
                walk.ran = true;
                let call = *call;
                walk.ungated.retain(|(old_call, _), _| *old_call == call);
                let response = predecoded_output
                    .unwrap_or_else(|| extract.response(blocks))
                    .map_err(GatesError::Facts)?;
                walk.push(out, model_out(walk.state.turn.clone(), response));
                let model_out = if mutated(Mutation::RebuildUnbased) {
                    walk.made
                } else {
                    walk.seq()
                };
                walk.state.output(call, blocks, extract, tools, keep_reads);
                let effect = live && gated_at(writer.live(), index, &mut walk.ahead);
                for block in 0..blocks.len() {
                    let Some(used) = used(extract, blocks, block) else {
                        continue;
                    };
                    let intent = Intent {
                        turn: Some(walk.state.turn.clone()),
                        call_id: used.id,
                        tool: used.tool,
                        target: IntentTarget::ToolUse(BlockRef {
                            model_out,
                            block: used.block,
                        }),
                        cell: false,
                    };
                    if effect && tools.effect(&intent.tool).needs_row() {
                        walk.push(out, Fact::Intent(intent));
                    } else {
                        walk.ungated.insert((call, block as u64), intent);
                    }
                }
            }
            Entry::Result {
                call,
                block,
                status,
                content,
            } => {
                let (call, block, status) = (*call, *block, *status);
                if call + 1 < walk.state.calls || walk.state.resulted.contains(&(call, block)) {
                    walk.ungated.remove(&(call, block));
                    walk.state.resulted.insert((call, block));
                    return Ok(false);
                }
                let Some(call_id) = walk.state.id_of(call, block).map(str::to_owned) else {
                    return Err(GatesError::Facts(format!(
                        "a result names call {call} block {block} without a tool use"
                    )));
                };
                let output = match predecoded_output {
                    Some(output) => output,
                    None => {
                        let bytes = self.read_content(content).await?;
                        match content {
                            Content::Workspace { .. } => extract.contained(status, &bytes),
                            _ => extract.output(status, &bytes),
                        }
                    }
                }
                .map_err(GatesError::Facts)?;
                if let Some(intent) = walk.ungated.remove(&(call, block)) {
                    walk.push(out, Fact::Intent(intent));
                }
                walk.state.resulted.insert((call, block));
                walk.push(
                    out,
                    Fact::EffectResult(EffectResult {
                        call_id,
                        output,
                        duration_ns: None,
                        status: None,
                        tool: None,
                        structured_result: None,
                    }),
                );
            }
            Entry::Template(digest) => {
                let digest = *digest;
                let decision = json(&self.template_body(&digest).await?)?;
                if extract.decided(&decision) == Decided::Template {
                    walk.state.template = Some(digest);
                    walk.state.route = None;
                }
                walk.apply_settlement(&decision, extract);
                walk.push(out, Fact::Decision(Decision::Backend(decision)));
            }
            Entry::Value { what, bytes } => {
                let (what, bytes) = (*what, bytes.clone());
                match what {
                    ValueKind::Time => {
                        let millis: [u8; MILLIS_BYTES] =
                            bytes.as_slice().try_into().map_err(|_| {
                                GatesError::Facts("a time value is not eight bytes".to_owned())
                            })?;
                        walk.push(
                            out,
                            Fact::Decision(Decision::Time {
                                unix_millis: u64::from_le_bytes(millis),
                            }),
                        );
                    }
                    ValueKind::Id => walk.push(
                        out,
                        Fact::Decision(Decision::Id {
                            id: String::from_utf8(bytes)
                                .map_err(|error| GatesError::Facts(error.to_string()))?,
                        }),
                    ),
                    ValueKind::Route => {
                        walk.state.route = Some(bytes.clone());
                        walk.push(
                            out,
                            Fact::Decision(Decision::Route {
                                model: String::from_utf8(bytes)
                                    .map_err(|error| GatesError::Facts(error.to_string()))?,
                            }),
                        );
                    }
                    ValueKind::ContextNotice => {
                        let notice: crate::facts::StoredContextNotice =
                            serde_json::from_slice(&bytes)
                                .map_err(|error| GatesError::Facts(error.to_string()))?;
                        let turn = if notice.turn.is_empty() {
                            walk.state.turn.clone()
                        } else {
                            notice.turn
                        };
                        walk.push(
                            out,
                            Fact::Marker(Marker::ContextNotice {
                                turn,
                                role: notice.role,
                                text: notice.text,
                                after_model_call_index: notice.after_model_call_index,
                            }),
                        );
                    }
                    ValueKind::TurnCost => {
                        let bytes: [u8; 8] = bytes.as_slice().try_into().map_err(|_| {
                            GatesError::Facts(format!(
                                "stored turn cost has {} bytes, expected 8",
                                bytes.len()
                            ))
                        })?;
                        walk.pending_cost =
                            (!mutated(Mutation::TurnCostUnread)).then(|| f64::from_le_bytes(bytes));
                    }
                }
            }
            Entry::Summary(content) => {
                let bytes = self.read_content(content).await?;
                walk.summarized = Some(extract.summary(&bytes).map_err(GatesError::Facts)?);
            }
            Entry::Close(outcome) => {
                let turn = walk
                    .started
                    .take()
                    .unwrap_or_else(|| walk.state.turn.clone());
                let last = walk.seq();
                let cost = walk.pending_cost.take();
                walk.push(out, closed(turn, *outcome, last, cost));
                walk.state.closed();
                return Ok(true);
            }
            Entry::Seen(_) => walk.summarize(out),
            Entry::Tools(_) => {}
        }
        Ok(false)
    }
}

fn text_of(value: &serde_json::Value, bytes: &[u8]) -> String {
    nanocode_durability_core::prompt_text(value)
        .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned())
}

fn pending_steer(input: &Input<Box<RawValue>>) -> bool {
    matches!(input.kind, InputKind::Steer { .. })
        && pending_after(&input.metadata).is_some()
        && !mutated(Mutation::HistoryPendingSteersShown)
}

pub(crate) async fn steer_read(
    store: &dyn GateStore,
    session: &Session,
    steer: ClientId,
) -> Result<Option<bool>, GatesError> {
    let mut resume = nanocode_gatelog::Resume::new(session.key());
    let head = match store.live(session, &mut resume).await {
        Ok(head) => head,
        Err(StoreError::NotCommitted(_)) => return Ok(None),
        Err(error) => return Err(GatesError::Store(error)),
    };
    let live = resume
        .finish(head)
        .map_err(|error| GatesError::Facts(error.to_string()))?;
    let mut read = SteerRead::new(steer);
    for entry in live.iter() {
        if let Some(answer) = read.feed(&entry.entry) {
            return Ok(answer);
        }
    }
    Ok(read.finish(live.seen(&steer)))
}

pub(crate) struct SteerRead {
    steer: ClientId,
    held: bool,
    open: bool,
}

impl SteerRead {
    pub(crate) const fn new(steer: ClientId) -> Self {
        Self {
            steer,
            held: false,
            open: false,
        }
    }

    pub(crate) fn feed(&mut self, entry: &Entry) -> Option<Option<bool>> {
        match entry {
            Entry::Input {
                class: InputClass::Steer,
                id,
                ..
            } if *id == self.steer => self.held = true,
            Entry::Input {
                class: InputClass::Prompt | InputClass::Harness,
                ..
            } => self.open = true,
            Entry::Output { .. } if self.held => return Some(Some(true)),
            Entry::Close(outcome) if self.held => {
                return Some(Some(*outcome == Outcome::Completed));
            }
            Entry::Close(_) => self.open = false,
            _ => {}
        }
        None
    }

    pub(crate) fn finish(self, seen: bool) -> Option<bool> {
        let open = self.open && !mutated(Mutation::SteerOpenUnread);
        (!(self.held || (open && !seen))).then_some(seen)
    }
}

fn decompress_chunks(
    rows: Vec<(ChunkKey, Vec<u8>)>,
    live: &LiveContext,
) -> Result<HashMap<Hash, Vec<u8>>, GatesError> {
    let items: Vec<(Hash, Vec<u8>, Option<u64>)> = rows
        .into_iter()
        .map(|(key, body)| (key.hash, body, live.compressed(key.seq)))
        .collect();
    let decode_one = |(hash, body, compressed): (Hash, Vec<u8>, Option<u64>)| {
        into_chunk_body(ChunkRow { hash, body }, compressed)
            .map(|decoded| (hash, decoded))
            .map_err(|error| GatesError::Facts(error.to_string()))
    };
    #[cfg(not(target_family = "wasm"))]
    let items = match try_parallel_map(items, decode_one) {
        Ok(parts) => return parts.into_iter().collect(),
        Err(items) => items,
    };
    items.into_iter().map(decode_one).collect()
}

fn spliced_item(value: serde_json::Value) -> Option<FactTranscriptItem> {
    let serde_json::Value::Object(mut map) = value else {
        return None;
    };
    let take_str =
        |map: &mut serde_json::Map<String, serde_json::Value>, key: &str| match map.remove(key) {
            Some(serde_json::Value::String(s)) => s,
            _ => String::new(),
        };
    match map.get("kind").and_then(serde_json::Value::as_str)? {
        "user" => Some(FactTranscriptItem::User(take_str(&mut map, "text"))),
        "reasoning" => Some(FactTranscriptItem::Reasoning(take_str(&mut map, "text"))),
        "assistant" => Some(FactTranscriptItem::Assistant(take_str(&mut map, "text"))),
        "tool" => Some(FactTranscriptItem::Tool {
            call_id: take_str(&mut map, "call_id"),
            name: take_str(&mut map, "name"),
            arguments: take_str(&mut map, "arguments"),
            parent_call_id: match map.remove("parent_call_id") {
                Some(serde_json::Value::String(s)) => Some(s),
                _ => None,
            },
        }),
        "tool_result" => Some(FactTranscriptItem::ToolResult {
            call_id: take_str(&mut map, "call_id"),
            output: take_str(&mut map, "output"),
            outcome: match map.get("outcome").and_then(serde_json::Value::as_str) {
                Some("failed") => FactToolOutcome::Failed,
                Some("unknown") => FactToolOutcome::Unknown,
                _ => FactToolOutcome::Completed,
            },
        }),
        _ => None,
    }
}

pub(crate) struct Preloaded {
    pub(crate) resumable: crate::writer::Resumable,
    pub(crate) decoded_chunks: HashMap<Hash, Vec<u8>>,
}

async fn load_plain_chunks(
    store: &dyn GateStore,
    session: &Session,
    live: &LiveContext,
    prefetched: Vec<(ChunkKey, Vec<u8>)>,
) -> Result<HashMap<Hash, Vec<u8>>, GatesError> {
    let known: HashSet<ChunkKey> = prefetched.iter().map(|(k, _)| *k).collect();
    let keys: Vec<_> = live.chunk_keys().filter(|k| !known.contains(k)).collect();
    let mut bodies = ChunkVec(prefetched);
    if !keys.is_empty() {
        store.chunks(session, &keys, &mut bodies).await?;
    }
    decompress_chunks(bodies.0, live)
}

fn resolve_plain_bytes<'a>(
    live: &'a LiveContext,
    plain: &'a HashMap<Hash, Vec<u8>>,
    content: &'a Content,
) -> Result<Cow<'a, [u8]>, GatesError> {
    match live.resolve(content) {
        Cow::Borrowed(Content::Inline(bytes)) => Ok(Cow::Borrowed(bytes.as_slice())),
        Cow::Owned(Content::Inline(bytes)) => Ok(Cow::Owned(bytes)),
        resolved => {
            match &*resolved {
                Content::Chunks { chunks, .. } => {
                    if chunks.len() == 1 {
                        let body = plain.get(&chunks[0].hash).ok_or_else(|| {
                            GatesError::Facts("a chunk row is missing".to_owned())
                        })?;
                        return Ok(Cow::Borrowed(body.as_slice()));
                    }
                    let mut out = Vec::new();
                    for chunk in chunks {
                        out.extend_from_slice(plain.get(&chunk.hash).ok_or_else(|| {
                            GatesError::Facts("a chunk row is missing".to_owned())
                        })?);
                    }
                    Ok(Cow::Owned(out))
                }
                Content::Workspace { path, .. } => Ok(Cow::Owned(path.clone().into_bytes())),
                Content::Inline(bytes) => Ok(Cow::Owned(bytes.clone())),
                Content::Same { .. } => Err(GatesError::Facts(
                    "a repeated content names no inline content".to_owned(),
                )),
            }
        }
    }
}

fn lossy_cow(raw: Cow<'_, [u8]>) -> String {
    match raw {
        Cow::Borrowed(slice) => String::from_utf8_lossy(slice).into_owned(),
        Cow::Owned(vec) => match String::from_utf8(vec) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        },
    }
}

enum HistoryOut {
    Typed {
        transcript: Vec<FactTranscriptItem>,
        turns: Vec<FactTurn>,
        prompted: Option<usize>,
    },
    Json {
        transcript: Vec<serde_json::Value>,
        turns: Vec<serde_json::Value>,
        prompted: Option<usize>,
    },
}

impl HistoryOut {
    fn push_item(&mut self, item: FactTranscriptItem) {
        match self {
            Self::Typed { transcript, .. } => transcript.push(item),
            Self::Json { transcript, .. } => transcript.push(match item {
                FactTranscriptItem::User(text) => serde_json::json!({"kind": "user", "text": text}),
                FactTranscriptItem::Assistant(text) => {
                    serde_json::json!({"kind": "assistant", "text": text})
                }
                FactTranscriptItem::Reasoning(text) => {
                    serde_json::json!({"kind": "reasoning", "text": text})
                }
                FactTranscriptItem::Tool {
                    call_id,
                    name,
                    arguments,
                    ..
                } => serde_json::json!({
                    "kind": "tool", "call_id": call_id, "name": name, "arguments": arguments,
                }),
                FactTranscriptItem::ToolResult {
                    call_id,
                    output,
                    outcome,
                } => serde_json::json!({
                    "kind": "tool_result",
                    "call_id": call_id,
                    "output": output,
                    "outcome": match outcome {
                        FactToolOutcome::Completed => "completed",
                        FactToolOutcome::Failed => "failed",
                        FactToolOutcome::Unknown => "unknown",
                    },
                }),
            }),
        }
    }

    fn user(&mut self, text: String) {
        self.push_item(FactTranscriptItem::User(text));
    }

    fn assistant(&mut self, text: String) {
        self.push_item(FactTranscriptItem::Assistant(text));
    }

    fn reasoning(&mut self, text: String) {
        self.push_item(FactTranscriptItem::Reasoning(text));
    }

    fn tool(&mut self, call_id: String, name: String, arguments: String) {
        self.push_item(FactTranscriptItem::Tool {
            call_id,
            name,
            arguments,
            parent_call_id: None,
        });
    }

    fn tool_result(&mut self, call_id: String, output: String, status: Status) {
        let outcome = match status {
            Status::Ok => FactToolOutcome::Completed,
            Status::Error => FactToolOutcome::Failed,
            Status::Unknown | Status::NotRun => FactToolOutcome::Unknown,
        };
        self.push_item(FactTranscriptItem::ToolResult {
            call_id,
            output,
            outcome,
        });
    }

    fn prompt(
        &mut self,
        id: String,
        preview: Option<String>,
        text: String,
        input: serde_json::Value,
    ) {
        match self {
            Self::Typed {
                turns,
                transcript,
                prompted,
            } => {
                turns.push(FactTurn {
                    id,
                    preview,
                    status: FactTurnStatus::Pending,
                    input,
                });
                *prompted = Some(transcript.len());
            }
            Self::Json {
                turns,
                transcript,
                prompted,
            } => {
                turns.push(serde_json::json!({"id": id, "preview": preview, "status": PENDING, "input": input}));
                *prompted = Some(transcript.len());
            }
        }
        self.user(text);
    }

    fn splice(&mut self, items: Vec<serde_json::Value>) {
        match self {
            Self::Typed {
                transcript,
                prompted,
                ..
            } => {
                let spliced: Vec<_> = items.into_iter().filter_map(spliced_item).collect();
                if prompted.filter(|at| at + 1 == transcript.len()).is_some_and(|at| {
                    matches!(&transcript[at], FactTranscriptItem::User(p)
                        if spliced.iter().any(|i| matches!(i, FactTranscriptItem::User(t) if t == p)))
                }) {
                    transcript.pop();
                }
                transcript.extend(spliced);
            }
            Self::Json {
                transcript,
                prompted,
                ..
            } => {
                if prompted
                    .filter(|at| at + 1 == transcript.len())
                    .is_some_and(|at| {
                        items
                            .iter()
                            .any(|i| i["kind"] == "user" && i["text"] == transcript[at]["text"])
                    })
                {
                    transcript.pop();
                }
                transcript.extend(items);
            }
        }
    }

    fn close_turn(&mut self, outcome: Outcome) {
        match self {
            Self::Typed { turns, .. } => {
                if let Some(turn) = turns
                    .iter_mut()
                    .rev()
                    .find(|t| t.status == FactTurnStatus::Pending)
                {
                    turn.status = match outcome {
                        Outcome::Completed => FactTurnStatus::Completed,
                        Outcome::Failed | Outcome::Interrupted => FactTurnStatus::Failed,
                        Outcome::Cancelled => FactTurnStatus::Cancelled,
                    };
                }
            }
            Self::Json { turns, .. } => {
                if let Some(turn) = turns.iter_mut().rev().find(|t| t["status"] == PENDING) {
                    turn["status"] = match outcome {
                        Outcome::Completed => "completed",
                        Outcome::Failed | Outcome::Interrupted => "failed",
                        Outcome::Cancelled => "cancelled",
                    }
                    .into();
                }
            }
        }
    }
}

fn walk_history(
    live: &LiveContext,
    plain: &HashMap<Hash, Vec<u8>>,
    extract: &dyn Extract,
    sink: &mut HistoryOut,
) -> Result<(), GatesError> {
    let mut predecoded_results: Vec<Option<String>> = Vec::new();
    #[cfg(not(target_family = "wasm"))]
    if !plain.is_empty() && live.len() >= 32 {
        let work: Vec<(usize, &[u8])> = live
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| match &entry.entry {
                Entry::Result { content, .. } => match live.resolve(content) {
                    Cow::Borrowed(Content::Chunks { chunks, .. }) if chunks.len() == 1 => {
                        plain.get(&chunks[0].hash).map(|b| (index, b.as_slice()))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        if let Ok(done) = try_parallel_map(work, |(index, slice)| {
            (index, String::from_utf8_lossy(slice).into_owned())
        }) {
            predecoded_results.resize_with(live.len(), || None);
            for (index, text) in done {
                predecoded_results[index] = Some(text);
            }
        }
    }
    let mut call_ids: HashMap<(u64, u64), String> = HashMap::new();
    for (entry_index, entry) in live.iter().enumerate() {
        match &entry.entry {
            Entry::Input { class, content, .. } => {
                let raw = resolve_plain_bytes(live, plain, content)?;
                let (input, _) = unframed(*class, &raw).map_err(GatesError::Facts)?;
                if pending_steer(&input) {
                    continue;
                }
                let value: serde_json::Value = serde_json::from_str(input.value.get())
                    .map_err(|error| GatesError::Facts(error.to_string()))?;
                match input.kind {
                    InputKind::Prompt => {
                        let text = text_of(&value, input.value.get().as_bytes());
                        let preview = nanocode_durability_core::preview_text(&text);
                        sink.prompt(input.turn, preview, text, value);
                    }
                    InputKind::Steer { .. }
                    | InputKind::Edit { .. }
                    | InputKind::AgentMessage(_) => {
                        sink.user(text_of(&value, input.value.get().as_bytes()));
                    }
                    InputKind::Harness => {
                        if let Ok(decision) = RawValue::from_string(input.value.get().to_owned()) {
                            sink.splice(extract.spliced(&decision));
                        }
                    }
                }
            }
            Entry::Output { call, blocks } => {
                for (at, block) in blocks.iter().enumerate() {
                    match block {
                        Block::Text(text) => {
                            if !mutated(Mutation::HistoryRepliesDropped) {
                                sink.assistant(text.clone());
                            }
                        }
                        Block::Thinking { text, .. } if !text.is_empty() => {
                            sink.reasoning(text.clone());
                        }
                        Block::ToolUse { id, input, .. } => {
                            let name = extract
                                .intended(blocks, at)
                                .map(|intended| intended.tool)
                                .unwrap_or_default();
                            call_ids.insert((*call, at as u64), id.clone());
                            sink.tool(
                                id.clone(),
                                name,
                                String::from_utf8_lossy(input).into_owned(),
                            );
                        }
                        Block::Native(bytes) => {
                            if let Some(native) = extract.native(blocks, at) {
                                call_ids.insert((*call, at as u64), native.id.clone());
                                sink.tool(
                                    native.id,
                                    native.tool,
                                    String::from_utf8_lossy(bytes).into_owned(),
                                );
                            } else if let Some(text) = extract.text(block)
                                && !mutated(Mutation::HistoryRepliesDropped)
                            {
                                sink.assistant(text);
                            }
                        }
                        Block::Thinking { .. } | Block::Redacted(_) | Block::Retrieve(_) => {}
                    }
                }
            }
            Entry::Result {
                call,
                block,
                status,
                content,
            } => {
                let call_id = call_ids.get(&(*call, *block)).cloned().ok_or_else(|| {
                    GatesError::Facts(format!(
                        "a result names call {call} block {block} without a tool use"
                    ))
                })?;
                let output = match predecoded_results
                    .get_mut(entry_index)
                    .and_then(Option::take)
                {
                    Some(text) => text,
                    None => lossy_cow(resolve_plain_bytes(live, plain, content)?),
                };
                sink.tool_result(call_id, output, *status);
            }
            Entry::Close(outcome) => {
                sink.close_turn(*outcome);
                call_ids.clear();
            }
            Entry::Template(_)
            | Entry::Value { .. }
            | Entry::Summary(_)
            | Entry::Seen(_)
            | Entry::Tools(_) => {}
        }
    }
    Ok(())
}

pub(crate) async fn history_typed(
    store: Arc<dyn GateStore>,
    session: &Session,
    policy: crate::Policy,
    extract: &dyn Extract,
) -> Result<(Option<FactHistory>, Option<Preloaded>), GatesError> {
    let Some(mut opened) =
        GateSession::open_if_present(Arc::clone(&store), session.clone(), policy).await?
    else {
        return Ok((None, None));
    };
    opened.tool_uses(extract).await?;
    let prefetched = std::mem::take(&mut opened.prefetched_chunks);
    let plain = load_plain_chunks(&*store, session, opened.live()?, prefetched).await?;
    let mut sink = HistoryOut::Typed {
        transcript: Vec::with_capacity(opened.live()?.len()),
        turns: Vec::new(),
        prompted: None,
    };
    walk_history(opened.live()?, &plain, extract, &mut sink)?;
    opened.decoded_chunks = plain;
    let HistoryOut::Typed {
        transcript, turns, ..
    } = sink
    else {
        unreachable!()
    };
    Ok((
        Some(FactHistory { transcript, turns }),
        opened.into_preloaded(),
    ))
}

pub(crate) async fn history(
    store: &dyn GateStore,
    session: &Session,
    extract: &dyn Extract,
) -> Result<Option<serde_json::Value>, GatesError> {
    let (mut live, prefetched) = if store.reads_snapshots()
        && let Some((_, _, live, _, prefetched_chunks, _)) =
            GateSession::kept_live(store, session).await
    {
        (live, prefetched_chunks)
    } else {
        let mut resume = nanocode_gatelog::Resume::new(session.key());
        let head = match store.live(session, &mut resume).await {
            Ok(head) => head,
            Err(StoreError::NotCommitted(_)) => return Ok(None),
            Err(error) => return Err(GatesError::Store(error)),
        };
        let prefetched = resume.take_chunks();
        let live = resume
            .finish(head)
            .map_err(|error| GatesError::Facts(error.to_string()))?;
        (live, prefetched)
    };
    if let Some(names) = extract
        .tools()
        .filter(|_| !mutated(Mutation::ToolTableDropped))
    {
        live.retable(names, |id, tool, input| extract.unlisted(id, tool, input))?;
    }
    let plain = load_plain_chunks(store, session, &live, prefetched).await?;
    let mut sink = HistoryOut::Json {
        transcript: Vec::new(),
        turns: Vec::new(),
        prompted: None,
    };
    walk_history(&live, &plain, extract, &mut sink)?;
    let HistoryOut::Json {
        transcript, turns, ..
    } = sink
    else {
        unreachable!()
    };
    Ok(Some(serde_json::json!({
        "turns": turns,
        "transcript": transcript,
    })))
}
