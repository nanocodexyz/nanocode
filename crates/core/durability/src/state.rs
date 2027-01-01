use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt,
    ops::Range,
    sync::{Arc, OnceLock},
};

use nanocode_sync::{OrdMap, Vector};
use nanocode_sys::base64::STANDARD;

use crate::{EncodedPayload, Error, Result, StoreRecord};

const STATE_FORMAT: u8 = 4;
const SEALED_STATE_FORMAT: u8 = 5;
const INLINE_STATE_FORMAT: u8 = 6;
const HEAD_STATE_FORMAT: u8 = 7;
const RECEIPT_STATE_FORMAT: u8 = 8;
const STEER_STATE_FORMAT: u8 = 9;
const INDEX_STATE_FORMAT: u8 = 10;
const STEER_INDEX_STATE_FORMAT: u8 = 11;
const DEFAULT_STATE_FORMAT: u8 = STEER_INDEX_STATE_FORMAT;
const RECEIPT_RELEASE: &str = "build-de300ce";
const STATE_RELEASES: [(u8, Option<&str>); 7] = [
    (STATE_FORMAT, Some(RECEIPT_RELEASE)),
    (INLINE_STATE_FORMAT, Some(RECEIPT_RELEASE)),
    (HEAD_STATE_FORMAT, Some(RECEIPT_RELEASE)),
    (RECEIPT_STATE_FORMAT, Some(RECEIPT_RELEASE)),
    (STEER_STATE_FORMAT, Some("build-a0221eb")),
    (INDEX_STATE_FORMAT, Some("build-b9cf33f")),
    (STEER_INDEX_STATE_FORMAT, Some("build-4de86a6")),
];
const RECEIPT_PAGE: usize = 16;
const RECEIPT_LEAF: usize = 1;
const INDEX_BITS_PER_ID: u64 = 16;
const INDEX_PROBES: u64 = 11;

fn inv(msg: impl Into<String>) -> Error {
    Error::InvalidState(msg.into())
}

fn ensure(ok: bool, err: impl FnOnce() -> Error) -> Result<()> {
    if ok { Ok(()) } else { Err(err()) }
}

fn op_err(id: &str, detail: impl fmt::Display) -> Error {
    inv(format!("operation `{id}` {detail}"))
}

fn steer_err(id: &str, steer: impl fmt::Display, detail: impl fmt::Display) -> Error {
    inv(format!("steer {steer} in operation `{id}` {detail}"))
}

fn step_err(id: &str, step: &str, detail: impl fmt::Display) -> Error {
    inv(format!("step `{step}` in operation `{id}` {detail}"))
}

fn model_call_id(id: &str) -> Option<u32> {
    id.strip_prefix("model-")?.parse().ok()
}

fn overlaps(ranges: &[Range<u64>], start: u64, end: u64) -> bool {
    ranges.iter().any(|r| r.start < end && start < r.end)
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Transition {
    ExecutionAdvanced {
        operation_id: String,
        continuation: EncodedPayload,
    },
    OperationAccepted {
        operation_id: String,
        input: EncodedPayload,
    },
    StepStarted {
        operation_id: String,
        step_id: String,
        kind: String,
        input: EncodedPayload,
    },
    StepCompleted {
        operation_id: String,
        step_id: String,
        output: EncodedPayload,
    },
    SteerAccepted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
        operation_id: String,
        steer_index: u32,
        accepted_after_model_call_index: u32,
        input: EncodedPayload,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_key: Option<String>,
    },
    SteerWithdrawn {
        operation_id: String,
        steer_index: u32,
    },
    SteerBound {
        operation_id: String,
        steer_index: u32,
        model_call_index: u32,
    },
    OperationCompleted {
        operation_id: String,
        checkpoint: EncodedPayload,
        output: EncodedPayload,
    },
    OperationFailed {
        operation_id: String,
        checkpoint: EncodedPayload,
        error: String,
    },
    OperationCancelled {
        operation_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkpoint: Option<EncodedPayload>,
    },
    CheckpointCommitted {
        checkpoint: EncodedPayload,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum OperationStatus {
    Pending,
    Completed {
        checkpoint: EncodedPayload,
        #[serde(with = "crate::payload::step")]
        output: EncodedPayload,
    },
    Failed {
        checkpoint: EncodedPayload,
        error: String,
    },
    Cancelled {
        checkpoint: Option<EncodedPayload>,
    },
}

impl OperationStatus {
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        !matches!(self, Self::Pending)
    }

    const fn checkpoint(&self) -> Option<&EncodedPayload> {
        match self {
            Self::Completed { checkpoint, .. }
            | Self::Failed { checkpoint, .. }
            | Self::Cancelled {
                checkpoint: Some(checkpoint),
            } => Some(checkpoint),
            _ => None,
        }
    }

    const fn checkpoint_mut(&mut self) -> Option<&mut EncodedPayload> {
        match self {
            Self::Completed { checkpoint, .. }
            | Self::Failed { checkpoint, .. }
            | Self::Cancelled {
                checkpoint: Some(checkpoint),
            } => Some(checkpoint),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    EffectPending,
    Completed(#[serde(with = "crate::payload::step")] EncodedPayload),
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct StepState {
    pub kind: String,
    #[serde(with = "crate::payload::step")]
    pub input: EncodedPayload,
    pub status: StepStatus,
    pub attempts: u32,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct SteerState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    pub input: EncodedPayload,
    pub accepted_after_model_call_index: u32,
    pub model_call_index: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct IdentifiedSteerReceipt {
    pub input_key: String,
    pub index: u32,
    pub withdrawn: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct OperationState {
    #[serde(default, skip_serializing_if = "OrdMap::is_empty")]
    pub steer_receipts: OrdMap<String, IdentifiedSteerReceipt>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::payload::head"
    )]
    pub continuation: Option<EncodedPayload>,
    #[serde(default)]
    pub retired_model_calls: u32,
    pub retired_steers: u32,
    #[serde(with = "crate::payload::step")]
    pub input: EncodedPayload,
    pub status: OperationStatus,
    pub steps: BTreeMap<String, StepState>,
    #[serde(default, skip_serializing_if = "Vector::is_empty")]
    pub steers: Vector<SteerState>,
    #[serde(default, skip_serializing_if = "SealedSteers::is_empty")]
    steered: SealedSteers,
    accepted_order: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct SealedSteers {
    count: u32,
    levels: Vec<Vec<EncodedPayload>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    withdrawn: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    bound: Vec<(u32, u32)>,
    #[serde(skip)]
    loaded: bool,
}

impl SealedSteers {
    const fn is_empty(&self) -> bool {
        self.count == 0
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct SealedSteer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message_id: Option<String>,
    input: EncodedPayload,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_key: Option<String>,
    accepted_after_model_call_index: u32,
}

impl OperationState {
    pub const fn accepted_order(&self) -> u64 {
        self.accepted_order
    }

    #[must_use]
    pub const fn steers_loaded(&self) -> bool {
        self.steered.count == 0 || self.steered.loaded
    }

    fn steer_pos(&self, idx: u32) -> Option<usize> {
        usize::try_from(idx.checked_sub(self.retired_steers)?.checked_sub(1)?).ok()
    }

    #[must_use]
    pub fn steer_read(&self, message_id: &str) -> bool {
        let Some(r) = self.steer_receipts.get(message_id) else {
            return false;
        };
        !r.withdrawn
            && (matches!(self.status, OperationStatus::Completed { .. })
                || r.index <= self.retired_steers
                || self
                    .steer_pos(r.index)
                    .and_then(|p| self.steers.get(p))
                    .is_some_and(|s| s.model_call_index.is_some()))
    }

    #[must_use]
    pub fn model_calls_started(&self) -> u32 {
        let stepped = self
            .steps
            .iter()
            .filter(|(_, s)| s.kind == "model_call")
            .filter_map(|(id, _)| model_call_id(id));
        let bound = self.steers.iter().filter_map(|s| s.model_call_index);
        stepped
            .chain(bound)
            .fold(self.retired_model_calls, u32::max)
    }

    fn wire(&self) -> Cow<'_, Self> {
        if self.steered.count == 0 {
            return Cow::Borrowed(self);
        }
        let mut copy = self.clone();
        copy.steer_receipts = Default::default();
        copy.steers.clear();
        if self.steered.loaded {
            let mut bound = Vec::<(u32, u32)>::new();
            for (idx, s) in (self.retired_steers + 1..).zip(&self.steers) {
                let Some(call) = s.model_call_index else {
                    break;
                };
                match bound.last_mut() {
                    Some((through, last)) if *last == call => *through = idx,
                    _ => bound.push((idx, call)),
                }
            }
            copy.steered.bound = bound;
        }
        Cow::Owned(copy)
    }

    fn absorb_steers(&mut self, id: &str, slots: &[EncodedPayload]) -> Result<()> {
        if self.steered.loaded {
            return Ok(());
        }
        ensure(
            slots.len() == self.steered.count as usize
                && self.steers.is_empty()
                && self.steer_receipts.is_empty(),
            || {
                op_err(
                    id,
                    format_args!(
                        "seals {} steers and its records hold {}",
                        self.steered.count,
                        slots.len()
                    ),
                )
            },
        )?;
        let bound = std::mem::take(&mut self.steered.bound);
        let mut index = 0_u32;
        for (pos, slot) in (0_u32..).zip(slots) {
            let s: SealedSteer = slot.decode()?;
            let ord = &self.steered.withdrawn;
            let withdrawal = ord.iter().position(|p| *p == pos);
            let accepted_at = match withdrawal {
                None => {
                    index += 1;
                    index
                }
                Some(w) => {
                    let later = ord[w..].iter().filter(|p| **p < pos).count();
                    index + 1 + u32::try_from(later).unwrap_or(u32::MAX)
                }
            };
            let withdrawn = withdrawal.is_some();
            if let Some(mid) = &s.message_id {
                let input_key = s.input_key.unwrap_or_else(|| s.input.key().to_owned());
                self.steer_receipts.insert(
                    mid.clone(),
                    IdentifiedSteerReceipt {
                        input_key,
                        index: accepted_at,
                        withdrawn,
                    },
                );
            }
            if !withdrawn && index > self.retired_steers {
                self.steers.push_back(SteerState {
                    message_id: s.message_id,
                    input: s.input,
                    accepted_after_model_call_index: s.accepted_after_model_call_index,
                    model_call_index: bound.iter().find(|(t, _)| index <= *t).map(|(_, c)| *c),
                });
            }
        }
        self.steered.loaded = true;
        Ok(())
    }

    pub fn cancellation_requires_checkpoint(&self) -> bool {
        self.continuation.is_some()
            || self.retired_model_calls != 0
            || !self.steps.is_empty()
            || !self.steers.is_empty()
    }

    fn stages(&self) -> bool {
        self.input.stages_step()
            || self
                .continuation
                .as_ref()
                .is_some_and(EncodedPayload::stages_head)
            || self.status.checkpoint().is_some_and(EncodedPayload::stages)
            || matches!(&self.status, OperationStatus::Completed { output, .. } if output.stages_step())
            || self.steps.values().any(|s| {
                s.input.stages_step()
                    || matches!(&s.status, StepStatus::Completed(o) if o.stages_step())
            })
    }

    fn stage_unless(&mut self, recs: &mut Vec<StoreRecord>, known: &dyn Fn(&str) -> bool) {
        self.input.stage_step_unless(recs, known);
        if let Some(v) = &mut self.continuation {
            v.stage_head_unless(recs, known);
        }
        if let Some(cp) = self.status.checkpoint_mut() {
            cp.stage_unless(recs, known);
        }
        if let OperationStatus::Completed { output, .. } = &mut self.status {
            output.stage_step_unless(recs, known);
        }
        for s in self.steps.values_mut() {
            s.input.stage_step_unless(recs, known);
            if let StepStatus::Completed(o) = &mut s.status {
                o.stage_step_unless(recs, known);
            }
        }
    }

    fn settle(&mut self, status: OperationStatus) {
        if self.continuation.take().is_some() {
            self.retire_steps();
        }
        self.status = status;
        self.steered = SealedSteers::default();
    }

    fn retire_steps(&mut self) {
        for (id, s) in &self.steps {
            if s.kind == "model_call"
                && matches!(s.status, StepStatus::Completed(_))
                && let Some(i) = model_call_id(id)
            {
                self.retired_model_calls = self.retired_model_calls.max(i);
            }
        }
        self.steps.clear();
        let n = self
            .steers
            .iter()
            .take_while(|s| {
                s.model_call_index
                    .is_some_and(|i| i <= self.retired_model_calls)
            })
            .count();
        self.retired_steers += n as u32;
        self.steers = self.steers.skip(n);
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct SealedReceipts {
    count: u64,
    through: u64,
    #[serde(default)]
    levels: Vec<Vec<EncodedPayload>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    index: Option<SealedIndex>,
}

impl SealedReceipts {
    const fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn excludes(&self, id: &str) -> bool {
        self.index
            .as_ref()
            .is_some_and(|i| !i.filters.iter().any(|b| SealedIndex::has(b, id)))
    }
}

#[derive(Clone, Debug)]
pub struct CoveredPage {
    pub page: EncodedPayload,
    pub first: u64,
    pub level: usize,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct SealedIndex {
    filters: Vec<Vec<u8>>,
}

impl SealedIndex {
    const fn filter_of(pos: u64) -> usize {
        (pos / RECEIPT_PAGE as u64 + 1).ilog2() as usize
    }

    fn filter_bytes(f: usize) -> usize {
        usize::try_from(((RECEIPT_PAGE as u64) << f) * INDEX_BITS_PER_ID / 8)
            .expect("an index filter fits in memory")
    }

    fn matches(&self, count: u64) -> bool {
        let want = count
            .checked_sub(1)
            .map_or(0, |last| Self::filter_of(last) + 1);
        self.filters.len() == want
            && self
                .filters
                .iter()
                .enumerate()
                .all(|(f, b)| b.len() == Self::filter_bytes(f))
    }

    fn probes(id: &str) -> impl Iterator<Item = u64> {
        let hash = nanocode_digest::blake3(id.as_bytes());
        let (a, b) = hash.as_bytes().split_at(8);
        let start = u64::from_le_bytes(a.try_into().unwrap());
        let step = u64::from_le_bytes(b[..8].try_into().unwrap()) | 1;
        (0..INDEX_PROBES).map(move |p| start.wrapping_add(p.wrapping_mul(step)))
    }

    fn has(bits: &[u8], id: &str) -> bool {
        let mask = bits.len() as u64 * 8 - 1;
        Self::probes(id).all(|p| {
            let bit = p & mask;
            bits[(bit / 8) as usize] & (1 << (bit % 8)) != 0
        })
    }

    fn claimed(&self, id: &str, count: u64) -> Vec<Range<u64>> {
        self.filters
            .iter()
            .enumerate()
            .filter(|(_, b)| Self::has(b, id))
            .filter_map(|(f, _)| {
                let start = (RECEIPT_PAGE as u64) * ((1 << f) - 1);
                let r = start.min(count)..(start + ((RECEIPT_PAGE as u64) << f)).min(count);
                (!r.is_empty()).then_some(r)
            })
            .collect()
    }

    fn claiming(&self, id: &str) -> u64 {
        self.filters
            .iter()
            .enumerate()
            .take(u64::BITS as usize)
            .filter(|(_, b)| Self::has(b, id))
            .fold(0, |m, (f, _)| m | 1 << f)
    }

    fn insert_op(&mut self, id: &str, op: &OperationState, pos: u64) {
        self.insert(id, pos);
        for mid in op.steer_receipts.keys() {
            self.insert(mid, pos);
        }
    }

    fn insert(&mut self, id: &str, pos: u64) {
        let f = Self::filter_of(pos);
        while self.filters.len() <= f {
            self.filters
                .push(vec![0; Self::filter_bytes(self.filters.len())]);
        }
        let bits = &mut self.filters[f];
        let mask = bits.len() as u64 * 8 - 1;
        for p in Self::probes(id) {
            let bit = p & mask;
            bits[(bit / 8) as usize] |= 1 << (bit % 8);
        }
    }
}

impl serde::Serialize for SealedIndex {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.collect_seq(self.filters.iter().map(|b| STANDARD.encode(b)))
    }
}

impl<'de> serde::Deserialize<'de> for SealedIndex {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let filters = Vec::<String>::deserialize(d)?
            .iter()
            .map(|t| STANDARD.decode(t))
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(serde::de::Error::custom)?;
        Ok(Self { filters })
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiptPage {
    #[serde(default)]
    operations: BTreeMap<String, OperationState>,
    #[serde(default)]
    pages: Vec<EncodedPayload>,
}

#[derive(serde::Serialize)]
struct LeafPage<'a> {
    operations: BTreeMap<&'a str, &'a OperationState>,
}

#[derive(serde::Serialize)]
struct NodePage<'a> {
    pages: &'a [EncodedPayload],
}

#[derive(Clone, Debug, Default)]
struct Archive {
    operations: OrdMap<String, OperationState>,
    first: Option<(u64, String)>,
}

impl Archive {
    fn empty() -> Arc<Self> {
        static EMPTY: OnceLock<Arc<Archive>> = OnceLock::new();
        Arc::clone(EMPTY.get_or_init(|| Arc::new(Archive::default())))
    }

    fn insert(&mut self, id: String, op: OperationState) {
        if self
            .first
            .as_ref()
            .is_none_or(|(ord, _)| op.accepted_order < *ord)
        {
            self.first = Some((op.accepted_order, id.clone()));
        }
        self.operations.insert(id, op);
    }
}

#[derive(Clone, Copy)]
pub struct Operations<'a> {
    head: &'a BTreeMap<String, Arc<OperationState>>,
    archive: &'a Archive,
}

impl<'a> Operations<'a> {
    pub fn iter(self) -> impl Iterator<Item = (&'a String, &'a OperationState)> + 'a {
        self.archive
            .operations
            .iter()
            .chain(self.head.iter().map(|(id, op)| (id, &**op)))
    }
    pub fn values(self) -> impl Iterator<Item = &'a OperationState> + 'a {
        self.iter().map(|(_, op)| op)
    }
    pub fn keys(self) -> impl Iterator<Item = &'a String> + 'a {
        self.iter().map(|(id, _)| id)
    }
    #[must_use]
    pub fn len(self) -> usize {
        self.head.len() + self.archive.operations.len()
    }
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.head.is_empty() && self.archive.operations.is_empty()
    }
    #[must_use]
    pub fn get(self, id: &str) -> Option<&'a OperationState> {
        self.head
            .get(id)
            .map(Arc::as_ref)
            .or_else(|| self.archive.operations.get(id))
    }
    #[must_use]
    pub fn first_accepted(self) -> Option<(&'a String, &'a OperationState)> {
        if let Some((_, id)) = &self.archive.first {
            return self.archive.operations.get_key_value(id);
        }
        self.head
            .iter()
            .map(|(id, op)| (id, &**op))
            .min_by_key(|(_, op)| op.accepted_order)
    }
}

pub enum FirstReceipt {
    Operation(String, OperationState),
    Page(EncodedPayload),
}

#[derive(Debug)]
pub struct SteerScan {
    index: SealedIndex,
    operations: u64,
    pending: Vec<EncodedPayload>,
    through: u64,
}

impl SteerScan {
    #[must_use]
    pub fn next_pages(&mut self) -> Vec<EncodedPayload> {
        let pages = self
            .pending
            .split_off(self.pending.len().saturating_sub(RECEIPT_PAGE));
        assert!(pages.len() <= RECEIPT_PAGE);
        pages
    }

    pub fn absorb(&mut self, pages: &[EncodedPayload]) -> Result<()> {
        assert!(pages.len() <= RECEIPT_PAGE);
        for page in pages {
            let (ops, children) = JournalState::receipt_page(page)?;
            self.pending.extend(children.into_iter().rev());
            for (id, op) in &ops {
                validate_sealed(id, op, self.through, Some(page.key()))?;
                self.index.insert_op(id, op, self.operations);
                self.operations += 1;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct JournalState {
    revision: u64,
    operations: BTreeMap<String, Arc<OperationState>>,
    archive: Arc<Archive>,
    latest_checkpoint: Option<(u64, EncodedPayload)>,
    sealed: SealedReceipts,
    unloaded: u64,
    resident: u64,
    claimed_filters: u64,
    staged: Vec<StoreRecord>,
    sealing: Vec<OperationState>,
    inline_steers: bool,
    unindexed: bool,
    steers_indexed: bool,
    steers_unlabeled: bool,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct DurableCheckpoint {
    format: u8,
    operations: BTreeMap<String, Box<OperationState>>,
    latest_checkpoint: Option<EncodedPayload>,
    #[serde(default, skip_serializing_if = "SealedReceipts::is_empty")]
    sealed: SealedReceipts,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
#[serde(bound(deserialize = "R: serde::Deserialize<'de>"))]
pub struct RetainedCheckpoint<R> {
    pub nanocode_durable_state: DurableCheckpoint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nanocode_session: Option<R>,
}

struct WireOperations<'a>(&'a BTreeMap<String, Arc<OperationState>>);

impl serde::Serialize for WireOperations<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.collect_map(self.0.iter().map(|(id, op)| (id, op.wire())))
    }
}

#[derive(serde::Serialize)]
struct DurableCheckpointRef<'a> {
    format: u8,
    operations: WireOperations<'a>,
    latest_checkpoint: Option<&'a EncodedPayload>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sealed: Option<&'a SealedReceipts>,
}

#[derive(serde::Serialize)]
struct RetainedCheckpointRef<'a, R> {
    nanocode_durable_state: DurableCheckpointRef<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    nanocode_session: Option<&'a R>,
}

fn level_width(level: usize) -> Result<u64> {
    u32::try_from(level)
        .ok()
        .and_then(|l| RECEIPT_PAGE.checked_pow(l))
        .map(|w| w as u64 * RECEIPT_LEAF as u64)
        .ok_or_else(|| {
            inv(format!(
                "sealed receipt level {level} is deeper than a count reaches"
            ))
        })
}

fn seal_page(
    levels: &mut Vec<Vec<EncodedPayload>>,
    staged: &mut Vec<StoreRecord>,
    mut page: EncodedPayload,
) -> Result<()> {
    let mut level = 0;
    loop {
        page.stage(staged);
        if levels.len() == level {
            levels.push(Vec::new());
        }
        let entries = &mut levels[level];
        entries.push(page.reference());
        if entries.len() < RECEIPT_PAGE {
            return Ok(());
        }
        let pages = std::mem::take(entries);
        page = EncodedPayload::encode(&NodePage { pages: &pages })?;
        level += 1;
    }
}

impl Default for JournalState {
    fn default() -> Self {
        Self {
            revision: 0,
            operations: BTreeMap::new(),
            archive: Archive::empty(),
            latest_checkpoint: None,
            sealed: SealedReceipts::default(),
            unloaded: 0,
            resident: 0,
            claimed_filters: 0,
            staged: Vec::new(),
            sealing: Vec::new(),
            inline_steers: false,
            unindexed: false,
            steers_indexed: false,
            steers_unlabeled: Self::writable_format() < STEER_INDEX_STATE_FORMAT,
        }
    }
}

impl JournalState {
    pub const NEWEST_FORMAT: u8 = STEER_INDEX_STATE_FORMAT;

    #[must_use]
    pub fn state_formats() -> Vec<(u8, Option<&'static str>)> {
        let formats = STATE_RELEASES.to_vec();
        assert_eq!(formats.last().map(|(f, _)| *f), Some(Self::NEWEST_FORMAT));
        assert!(formats.is_sorted_by_key(|(f, _)| *f));
        formats
    }

    #[must_use]
    pub fn writable_format() -> u8 {
        assert!(
            STATE_RELEASES
                .iter()
                .any(|(f, r)| *f == DEFAULT_STATE_FORMAT && r.is_some())
        );
        assert!(DEFAULT_STATE_FORMAT <= Self::NEWEST_FORMAT);
        DEFAULT_STATE_FORMAT
    }

    pub fn write_format(&mut self, format: u8) -> Result<()> {
        ensure(
            (RECEIPT_STATE_FORMAT..=Self::NEWEST_FORMAT).contains(&format),
            || {
                inv(format!(
                    "state format {format} is not one this build writes ({RECEIPT_STATE_FORMAT} to {})",
                    Self::NEWEST_FORMAT
                ))
            },
        )?;
        let w = Self::writable_format();
        ensure(format <= w, || {
            inv(format!(
                "state format {format} is newer than the default state format {w}, which formats.txt records as deployed"
            ))
        })?;
        self.inline_steers = format < STEER_STATE_FORMAT;
        self.unindexed = format < INDEX_STATE_FORMAT;
        self.steers_unlabeled = format < STEER_INDEX_STATE_FORMAT;
        if self.unindexed {
            self.sealed.index = None;
        }
        Ok(())
    }

    pub fn stage_records(&mut self) -> Vec<StoreRecord> {
        self.stage_records_unless(&|_| false)
    }

    pub fn stage_records_unless(&mut self, known: &dyn Fn(&str) -> bool) -> Vec<StoreRecord> {
        let mut recs: Vec<_> = self.staged.drain(..).filter(|r| !known(&r.key)).collect();
        for mut op in std::mem::take(&mut self.sealing) {
            op.stage_unless(&mut recs, known);
        }
        for op in self.operations.values_mut() {
            if op.stages() {
                Arc::make_mut(op).stage_unless(&mut recs, known);
            }
        }
        if let Some((_, v)) = &mut self.latest_checkpoint {
            v.stage_unless(&mut recs, known);
        }
        recs.sort_unstable_by(|a, b| a.key.cmp(&b.key));
        recs.dedup_by(|a, b| a.key == b.key);
        recs
    }

    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    #[must_use]
    pub fn operations(&self) -> Operations<'_> {
        Operations {
            head: &self.operations,
            archive: &self.archive,
        }
    }

    #[must_use]
    pub const fn receipts_loaded(&self) -> bool {
        self.unloaded == 0
    }

    #[must_use]
    pub const fn receipts_indexed(&self) -> bool {
        self.unloaded == 0 || self.sealed.index.is_some()
    }

    #[must_use]
    pub fn receipts_exclude(&self, id: &str) -> bool {
        self.unloaded == 0
            || self.sealed.excludes(id)
            || self.sealed.index.as_ref().is_some_and(|i| {
                i.filters.len() <= u64::BITS as usize && i.claiming(id) & !self.claimed_filters == 0
            })
    }

    #[must_use]
    pub fn receipts_exclude_steer(&self, message_id: &str) -> bool {
        self.unloaded == 0 || self.steers_indexed && self.sealed.excludes(message_id)
    }

    #[must_use]
    pub fn first_receipt_page(&self) -> Option<EncodedPayload> {
        (self.unloaded != 0)
            .then(|| {
                self.sealed
                    .levels
                    .iter()
                    .rev()
                    .find_map(|l| l.first())
                    .cloned()
            })
            .flatten()
    }

    pub fn first_in_receipt_page(page: &EncodedPayload) -> Result<FirstReceipt> {
        let ReceiptPage { operations, pages } = page.decode()?;
        if let Some(child) = pages.into_iter().next() {
            return Ok(FirstReceipt::Page(child));
        }
        operations
            .into_iter()
            .min_by_key(|(_, op)| op.accepted_order)
            .map(|(id, op)| FirstReceipt::Operation(id, op))
            .ok_or_else(|| {
                inv(format!(
                    "sealed receipt page {} must hold either receipts or pages",
                    page.key()
                ))
            })
    }

    #[must_use]
    pub fn has_operations(&self) -> bool {
        !self.operations.is_empty() || !self.sealed.is_empty()
    }

    #[must_use]
    pub fn claimed_receipts(&self, id: &str) -> Option<Vec<Range<u64>>> {
        (self.unloaded != 0)
            .then(|| {
                self.sealed
                    .index
                    .as_ref()
                    .map(|i| i.claimed(id, self.sealed.count))
            })
            .flatten()
    }

    pub fn receipt_pages_covering(&self, ranges: &[Range<u64>]) -> Result<Vec<CoveredPage>> {
        let (mut covered, mut first) = (Vec::new(), 0);
        for (level, pages) in self.sealed.levels.iter().enumerate().rev() {
            let width = level_width(level)?;
            for page in pages {
                if overlaps(ranges, first, first + width) {
                    covered.push(CoveredPage {
                        page: page.clone(),
                        first,
                        level,
                    });
                }
                first += width;
            }
        }
        ensure(first == self.sealed.count, || {
            inv(format!(
                "sealed receipt levels cover {first} operations, not the {} their head records",
                self.sealed.count
            ))
        })?;
        Ok(covered)
    }

    pub fn receipt_children_covering(
        covered: &CoveredPage,
        page: &EncodedPayload,
        ranges: &[Range<u64>],
    ) -> Result<Vec<CoveredPage>> {
        assert!(covered.level > 0);
        let (ops, pages) = Self::receipt_page(page)?;
        let level = covered.level - 1;
        let width = level_width(level)?;
        ensure(ops.is_empty() && pages.len() == RECEIPT_PAGE, || {
            inv(format!(
                "sealed receipt node {} holds {} pages and {} receipts",
                page.key(),
                pages.len(),
                ops.len()
            ))
        })?;
        Ok((covered.first..)
            .step_by(usize::try_from(width).expect("a level width fits usize"))
            .zip(pages)
            .filter(|(first, _)| overlaps(ranges, *first, first + width))
            .map(|(first, page)| CoveredPage { page, first, level })
            .collect())
    }

    pub fn absorb_claimed(
        &mut self,
        id: &str,
        leaves: Vec<(CoveredPage, EncodedPayload)>,
    ) -> Result<bool> {
        let Some(index) = self.sealed.index.as_ref() else {
            return Ok(false);
        };
        let claiming = index.claiming(id);
        let mut taken = Vec::new();
        for (covered, page) in leaves {
            assert_eq!(covered.level, 0);
            let (ops, pages) = Self::receipt_page(&page)?;
            ensure(pages.is_empty(), || {
                inv(format!("sealed receipt leaf {} holds pages", page.key()))
            })?;
            let mut ordered: Vec<_> = ops.into_iter().collect();
            ordered.sort_by_key(|(_, op)| op.accepted_order);
            for (pos, (op_id, op)) in (covered.first..).zip(ordered) {
                if !index
                    .filters
                    .get(SealedIndex::filter_of(pos))
                    .is_some_and(|b| SealedIndex::has(b, &op_id))
                {
                    return Ok(false);
                }
                taken.push((op_id, op));
            }
        }
        for (op_id, op) in taken {
            validate_sealed(&op_id, &op, self.sealed.through, None)?;
            if self.archive.operations.contains_key(&op_id) {
                continue;
            }
            ensure(!self.operations.contains_key(&op_id), || {
                inv(format!("sealed operation `{op_id}` appears more than once"))
            })?;
            self.unloaded = self.unloaded.checked_sub(1).ok_or_else(|| {
                inv("sealed receipt pages hold more operations than their head records")
            })?;
            self.resident += 1;
            Arc::make_mut(&mut self.archive).insert(op_id, op);
        }
        if self.unloaded == 0 {
            self.resident = 0;
        }
        self.claimed_filters |= claiming;
        Ok(true)
    }

    #[must_use]
    pub fn receipt_pages(&self) -> Vec<EncodedPayload> {
        if self.unloaded == 0 {
            Vec::new()
        } else {
            self.sealed.levels.iter().flatten().cloned().collect()
        }
    }

    #[must_use]
    pub fn receipt_pages_oldest_first(&self) -> Vec<EncodedPayload> {
        if self.unloaded == 0 {
            Vec::new()
        } else {
            self.sealed.levels.iter().rev().flatten().cloned().collect()
        }
    }

    pub fn receipt_page(
        page: &EncodedPayload,
    ) -> Result<(BTreeMap<String, OperationState>, Vec<EncodedPayload>)> {
        let ReceiptPage { operations, pages } = page.decode()?;
        ensure(operations.is_empty() != pages.is_empty(), || {
            inv(format!(
                "sealed receipt page {} must hold either receipts or pages",
                page.key()
            ))
        })?;
        Ok((operations, pages))
    }

    pub fn absorb_receipt_pages(
        &mut self,
        pages: Vec<EncodedPayload>,
    ) -> Result<Vec<EncodedPayload>> {
        let mut children = Vec::new();
        for page in pages {
            let (ops, next) = Self::receipt_page(&page)?;
            children.extend(next);
            for (id, op) in ops {
                validate_sealed(&id, &op, self.sealed.through, Some(page.key()))?;
                if self.resident != 0 && self.archive.operations.contains_key(&id) {
                    self.resident -= 1;
                    continue;
                }
                ensure(
                    self.unloaded != 0 && self.operations().get(&id).is_none(),
                    || inv(format!("sealed operation `{id}` appears more than once")),
                )?;
                Arc::make_mut(&mut self.archive).insert(id, op);
                self.unloaded -= 1;
            }
        }
        if children.is_empty() {
            let left = self.unloaded + self.resident;
            ensure(left == 0, || {
                inv(format!(
                    "sealed receipt pages hold {left} fewer operations than their head records"
                ))
            })?;
            let mut orders = BTreeSet::new();
            ensure(
                self.operations()
                    .values()
                    .all(|op| orders.insert(op.accepted_order)),
                || inv("sealed operations repeat an acceptance order"),
            )?;
        }
        Ok(children)
    }

    #[must_use]
    pub fn steer_scan(&self) -> Option<SteerScan> {
        if self.unloaded == 0 || self.steers_indexed || self.unindexed {
            return None;
        }
        let mut pending = self.receipt_pages_oldest_first();
        pending.reverse();
        assert!(!pending.is_empty());
        Some(SteerScan {
            index: SealedIndex::default(),
            operations: 0,
            pending,
            through: self.sealed.through,
        })
    }

    pub fn index_steers(&mut self, scan: SteerScan) -> Result<()> {
        assert!(scan.pending.is_empty() && !self.steers_indexed);
        ensure(scan.operations == self.sealed.count, || {
            inv(format!(
                "sealed receipt pages hold {} operations, not the {} their head records",
                scan.operations, self.sealed.count
            ))
        })?;
        self.sealed.index = Some(scan.index);
        self.steers_indexed = true;
        Ok(())
    }

    pub fn seal_receipts(&mut self) -> Result<()> {
        ensure(self.receipts_indexed(), || {
            inv("receipts cannot be sealed before the sealed pages are loaded")
        })?;
        if (self.sealed.index.is_none() || (!self.steers_indexed && self.unloaded == 0))
            && !self.unindexed
        {
            assert_eq!(self.archive.operations.len() as u64, self.sealed.count);
            let mut index = SealedIndex::default();
            for (pos, (id, op)) in (0..).zip(self.archive.operations.iter()) {
                index.insert_op(id, op, pos);
            }
            self.sealed.index = Some(index);
            self.steers_indexed = true;
        }
        let mut head: Vec<_> = self
            .operations
            .iter()
            .map(|(id, op)| (id.as_str(), &**op))
            .collect();
        head.sort_by_key(|(_, op)| op.accepted_order);
        let settled = head
            .iter()
            .take_while(|(_, op)| op.status.is_terminal())
            .count();
        let sealed: Vec<String> = head[..settled / RECEIPT_LEAF * RECEIPT_LEAF]
            .iter()
            .map(|(id, _)| (*id).to_owned())
            .collect();
        for chunk in sealed.chunks(RECEIPT_LEAF) {
            for id in chunk {
                if let Some(op) = self.operations.get_mut(id) {
                    self.sealing.push(OperationState::clone(op));
                    Arc::make_mut(op).stage_unless(&mut Vec::new(), &|_| true);
                }
            }
            let ops = chunk
                .iter()
                .filter_map(|id| Some((id.as_str(), &**self.operations.get(id)?)))
                .collect();
            let page = EncodedPayload::encode(&LeafPage { operations: ops })?;
            seal_page(&mut self.sealed.levels, &mut self.staged, page)?;
            if let Some(op) = chunk.last().and_then(|id| self.operations.get(id)) {
                self.sealed.through = op.accepted_order;
            }
            if let Some(index) = &mut self.sealed.index {
                for (pos, id) in (self.sealed.count..).zip(chunk) {
                    let op = self.operations.get(id).ok_or_else(|| {
                        inv(format!(
                            "sealed operation {id} left the head before its index"
                        ))
                    })?;
                    index.insert_op(id, op, pos);
                }
            }
            self.sealed.count += chunk.len() as u64;
        }
        if !sealed.is_empty() {
            if self.unloaded != 0 {
                self.resident += sealed.len() as u64;
            }
            let archive = Arc::make_mut(&mut self.archive);
            for id in sealed {
                if let Some(op) = self.operations.remove(&id) {
                    archive.insert(id, Arc::unwrap_or_clone(op));
                }
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn steers_loaded(&self) -> bool {
        self.operations.values().all(|op| op.steers_loaded())
    }

    #[must_use]
    pub fn steer_pages(&self) -> Vec<(String, Vec<Vec<EncodedPayload>>)> {
        self.operations
            .iter()
            .filter(|(_, op)| !op.steers_loaded())
            .map(|(id, op)| (id.clone(), op.steered.levels.clone()))
            .collect()
    }

    pub fn steer_page_children(pages: &[EncodedPayload]) -> Result<Vec<EncodedPayload>> {
        let mut children = Vec::new();
        for page in pages {
            let ReceiptPage { operations, pages } = page.decode()?;
            ensure(operations.is_empty() && !pages.is_empty(), || {
                inv(format!("sealed steer page {} must hold pages", page.key()))
            })?;
            children.extend(pages);
        }
        Ok(children)
    }

    pub fn absorb_steers(&mut self, id: &str, slots: &[EncodedPayload]) -> Result<()> {
        let rev = self.revision;
        let op = self
            .operations
            .get_mut(id)
            .map(Arc::make_mut)
            .ok_or_else(|| op_err(id, "was not accepted"))?;
        op.absorb_steers(id, slots)?;
        validate_operation(id, op, rev)
    }

    #[must_use]
    pub fn operation(&self, id: &str) -> Option<&OperationState> {
        self.operations().get(id)
    }

    #[must_use]
    pub fn pending_operations(&self) -> Vec<(&str, &OperationState)> {
        let mut ops: Vec<_> = self
            .operations
            .iter()
            .filter(|(_, op)| !op.status.is_terminal())
            .map(|(id, op)| (id.as_str(), &**op))
            .collect();
        ops.sort_by_key(|(_, op)| op.accepted_order);
        ops
    }

    pub fn first_pending_operation(&self) -> Option<(&str, &OperationState)> {
        self.first_pending_operation_where(|_| true)
    }

    pub fn first_pending_operation_where(
        &self,
        mut pred: impl FnMut(&str) -> bool,
    ) -> Option<(&str, &OperationState)> {
        self.operations
            .iter()
            .filter(|(id, op)| !op.status.is_terminal() && pred(id.as_str()))
            .min_by_key(|(_, op)| op.accepted_order)
            .map(|(id, op)| (id.as_str(), &**op))
    }

    #[must_use]
    pub fn latest_checkpoint(&self) -> Option<&EncodedPayload> {
        self.latest_checkpoint.as_ref().map(|(_, cp)| cp)
    }

    #[must_use]
    pub fn format(&self) -> u8 {
        let indexed = self.sealed.index.is_some() && !self.sealed.is_empty();
        if indexed && self.steers_indexed && !self.steers_unlabeled {
            STEER_INDEX_STATE_FORMAT
        } else if indexed {
            INDEX_STATE_FORMAT
        } else if self.operations.values().any(|o| !o.steered.is_empty()) {
            STEER_STATE_FORMAT
        } else if !self.sealed.is_empty()
            || self.operations.values().any(|o| {
                o.input.is_step_inline()
                    || matches!(&o.status, OperationStatus::Completed { output, .. } if output.is_step_inline())
            })
        {
            RECEIPT_STATE_FORMAT
        } else if self.operations.values().any(|o| o.continuation.as_ref().is_some_and(EncodedPayload::is_head_inline)) {
            HEAD_STATE_FORMAT
        } else if self.operations.values().any(|o| {
            o.steps.values().any(|s| {
                s.input.is_step_inline()
                    || matches!(&s.status, StepStatus::Completed(out) if out.is_step_inline())
            })
        }) {
            INLINE_STATE_FORMAT
        } else {
            STATE_FORMAT
        }
    }

    pub fn checkpoint_payload<R: serde::Serialize>(&self, session: Option<&R>) -> Result<String> {
        serde_json::to_string(&RetainedCheckpointRef {
            nanocode_durable_state: DurableCheckpointRef {
                format: self.format(),
                operations: WireOperations(&self.operations),
                latest_checkpoint: self.latest_checkpoint(),
                sealed: (!self.sealed.is_empty()).then_some(&self.sealed),
            },
            nanocode_session: session,
        })
        .map_err(Error::InvalidPayload)
    }

    pub fn retain_terminal_receipts(&mut self, limit: usize) -> bool {
        let mut changed = false;
        if !self.sealed.is_empty() && self.unloaded == 0 {
            self.sealed = SealedReceipts::default();
            let archive = Arc::unwrap_or_clone(std::mem::take(&mut self.archive));
            self.operations.extend(
                archive
                    .operations
                    .into_iter()
                    .map(|(k, v)| (k, Arc::new(v))),
            );
            changed = true;
        }
        let before = self.operations.len();
        let mut orders: Vec<_> = self
            .operations
            .values()
            .filter(|o| o.status.is_terminal())
            .map(|o| o.accepted_order)
            .collect();
        if orders.len() > limit {
            let drop_n = orders.len() - limit;
            let keep_from = (limit > 0).then(|| *orders.select_nth_unstable(drop_n).1);
            self.operations.retain(|_, o| {
                !o.status.is_terminal() || keep_from.is_some_and(|k| o.accepted_order >= k)
            });
        }
        changed |= self.operations.len() != before;
        for op in self.operations.values_mut().filter(|o| {
            o.status.is_terminal()
                && (!o.steps.is_empty() || o.continuation.is_some() || !o.steers.is_empty())
        }) {
            let op = Arc::make_mut(op);
            op.steps.clear();
            op.continuation = None;
            op.steers.clear();
            changed = true;
        }
        changed
    }

    pub fn from_checkpoint(rev: u64, cp: DurableCheckpoint) -> Result<Self> {
        ensure(rev > 0, || {
            inv("a compacted state checkpoint must have a positive revision")
        })?;
        let sealed = cp.sealed;
        let ok_fmt = match cp.format {
            STATE_FORMAT => sealed.is_empty(),
            RECEIPT_STATE_FORMAT => {
                !crate::sim::mutated(crate::sim::Mutation::StateFormatForgotten)
            }
            SEALED_STATE_FORMAT
            | INLINE_STATE_FORMAT
            | HEAD_STATE_FORMAT
            | STEER_STATE_FORMAT
            | INDEX_STATE_FORMAT
            | STEER_INDEX_STATE_FORMAT => true,
            _ => false,
        };
        ensure(ok_fmt, || {
            inv(format!("unsupported state format {}", cp.format))
        })?;
        let want_idx = matches!(cp.format, INDEX_STATE_FORMAT | STEER_INDEX_STATE_FORMAT)
            && !sealed.is_empty();
        ensure(
            sealed.through <= rev
                && sealed.count <= sealed.through
                && sealed.is_empty() == sealed.levels.iter().all(Vec::is_empty)
                && want_idx == sealed.index.is_some()
                && sealed
                    .index
                    .as_ref()
                    .is_none_or(|i| i.matches(sealed.count)),
            || inv("sealed receipts do not match their head"),
        )?;
        let mut orders = BTreeSet::new();
        for (id, op) in &cp.operations {
            validate_operation(id, op, rev)?;
            ensure(
                op.accepted_order > sealed.through && orders.insert(op.accepted_order),
                || op_err(id, "has an invalid compacted acceptance order"),
            )?;
        }
        let latest_checkpoint = cp.latest_checkpoint.map(|latest| {
            let shared = cp.operations.values().rev().find_map(|o| {
                let c = o.status.checkpoint()?;
                (c == &latest).then(|| c.clone())
            });
            (rev, shared.unwrap_or(latest))
        });
        let state = Self {
            revision: rev,
            operations: cp
                .operations
                .into_iter()
                .map(|(k, v)| (k, Arc::from(v)))
                .collect(),
            latest_checkpoint,
            unloaded: sealed.count,
            steers_indexed: sealed.is_empty() || cp.format == STEER_INDEX_STATE_FORMAT,
            sealed,
            ..Self::default()
        };
        for (id, op) in &state.operations {
            if op.status.checkpoint().is_some() {
                state.ensure_prior_terminal(id)?;
            }
        }
        Ok(state)
    }

    fn check_next(&self, rev: u64) -> Result<()> {
        let exp = self
            .revision
            .checked_add(1)
            .ok_or_else(|| inv("state revision exceeded the u64 range"))?;
        ensure(rev == exp, || {
            inv(format!("expected revision {exp}, found {rev}"))
        })
    }

    pub fn validate_transition(&self, rev: u64, entry: &Transition) -> Result<()> {
        self.check_next(rev)?;
        self.validate(entry)
    }

    pub fn apply_transition(&mut self, rev: u64, entry: Transition) -> Result<()> {
        self.validate_transition(rev, &entry)?;
        self.apply(rev, entry)?;
        self.revision = rev;
        Ok(())
    }

    pub fn apply_within(&mut self, rev: u64, entry: Transition) -> Result<()> {
        ensure(rev != 0 && rev == self.revision, || {
            inv(format!("expected revision {}, found {rev}", self.revision))
        })?;
        ensure(
            !matches!(entry, Transition::OperationAccepted { .. })
                || !self.operations.values().any(|o| o.accepted_order == rev),
            || inv("one revision accepted more than one operation"),
        )?;
        self.validate(&entry)?;
        self.apply(rev, entry)
    }

    pub fn retracted(revision: u64) -> Self {
        Self {
            revision,
            ..Self::default()
        }
    }

    pub fn advance_revision(&mut self, rev: u64) -> Result<()> {
        self.check_next(rev)?;
        self.revision = rev;
        Ok(())
    }

    fn active_pending(&self, id: &str) -> Result<&OperationState> {
        self.ensure_prior_terminal(id)?;
        self.pending_op(id)
    }

    fn validate(&self, entry: &Transition) -> Result<()> {
        if let Some(id) = entry.operation_id() {
            nonempty(id, "operation ID")?;
        }
        match entry {
            Transition::ExecutionAdvanced {
                operation_id: id, ..
            } => {
                let op = self.active_pending(id)?;
                ensure(
                    !op.steps
                        .values()
                        .any(|s| matches!(s.status, StepStatus::EffectPending)),
                    || op_err(id, "cannot advance past an unsettled effect"),
                )?;
            }
            Transition::OperationAccepted {
                operation_id: id, ..
            } => {
                ensure(self.receipts_exclude(id), || {
                    op_err(id, "was accepted before the sealed receipts were loaded")
                })?;
                ensure(self.operations().get(id).is_none(), || {
                    op_err(id, "was accepted more than once")
                })?;
            }
            Transition::StepStarted {
                operation_id: id,
                step_id: sid,
                kind,
                input,
            } => {
                nonempty(sid, "step ID")?;
                nonempty(kind, "step kind")?;
                let op = self.active_pending(id)?;
                ensure(
                    !(kind == "model_call"
                        && model_call_id(sid).is_some_and(|i| i <= op.retired_model_calls)),
                    || inv("cannot execute a retired model batch"),
                )?;
                if let Some(s) = op.steps.get(sid) {
                    ensure(s.kind == *kind && s.input == *input, || {
                        Error::StepChanged {
                            operation_id: id.clone(),
                            step_id: sid.clone(),
                        }
                    })?;
                    ensure(!matches!(s.status, StepStatus::Completed(_)), || {
                        inv(format!(
                            "settled step `{sid}` in operation `{id}` restarted"
                        ))
                    })?;
                    ensure(s.attempts < u32::MAX, || {
                        step_err(id, sid, "exceeded the attempt counter range")
                    })?;
                }
            }
            Transition::StepCompleted {
                operation_id: id,
                step_id: sid,
                ..
            } => {
                nonempty(sid, "step ID")?;
                let op = self.active_pending(id)?;
                let s = op
                    .steps
                    .get(sid)
                    .ok_or_else(|| step_err(id, sid, "completed before start"))?;
                ensure(!matches!(s.status, StepStatus::Completed(_)), || {
                    step_err(id, sid, "completed more than once")
                })?;
            }
            Transition::SteerAccepted {
                operation_id: id,
                steer_index: si,
                accepted_after_model_call_index: after,
                message_id: mid,
                ..
            } => {
                let op = self.active_pending(id)?;
                ensure(!(*after == 0 && op.model_calls_started() != 0), || {
                    steer_err(id, si, "has an invalid acceptance boundary")
                })?;
                ensure(
                    !mid.as_ref()
                        .is_some_and(|m| m.is_empty() || op.steer_receipts.contains_key(m)),
                    || inv("steer identity was already accepted or is empty"),
                )?;
                let exp = u32::try_from(op.steers.len())
                    .ok()
                    .and_then(|n| n.checked_add(op.retired_steers)?.checked_add(1))
                    .ok_or_else(|| op_err(id, "exceeded the steer counter range"))?;
                ensure(*si == exp, || {
                    op_err(id, format_args!("expected steer {exp}, found {si}"))
                })?;
            }
            Transition::SteerWithdrawn {
                operation_id: id,
                steer_index: si,
            } => {
                let op = self.active_pending(id)?;
                let is_last = si
                    .checked_sub(op.retired_steers)
                    .and_then(|i| usize::try_from(i).ok())
                    == Some(op.steers.len());
                ensure(
                    is_last
                        && op
                            .steers
                            .last()
                            .is_some_and(|s| s.model_call_index.is_none()),
                    || steer_err(id, si, "is not the latest unbound steer"),
                )?;
            }
            Transition::SteerBound {
                operation_id: id,
                steer_index: si,
                model_call_index: mc,
            } => {
                self.ensure_prior_terminal(id)?;
                ensure(*mc != 0, || {
                    steer_err(id, si, "has an invalid model boundary")
                })?;
                let op = self.pending_op(id)?;
                let pos = op.steer_pos(*si);
                let s = pos
                    .and_then(|i| op.steers.get(i))
                    .ok_or_else(|| steer_err(id, si, "was bound before acceptance"))?;
                ensure(*mc > s.accepted_after_model_call_index, || {
                    steer_err(
                        id,
                        si,
                        format_args!(
                            "cannot bind to model call {mc} after acceptance at {}",
                            s.accepted_after_model_call_index
                        ),
                    )
                })?;
                ensure(s.model_call_index.is_none(), || {
                    steer_err(id, si, "was bound more than once")
                })?;
                if let Some(prev) = pos.and_then(|i| i.checked_sub(1)) {
                    let prev_mc = op.steers[prev]
                        .model_call_index
                        .ok_or_else(|| steer_err(id, si, "was bound before an earlier steer"))?;
                    ensure(*mc >= prev_mc, || {
                        steer_err(id, si, "moved before an earlier steer")
                    })?;
                }
            }
            Transition::OperationCompleted {
                operation_id: id, ..
            } => {
                let op = self.active_pending(id)?;
                ensure(
                    op.steps
                        .values()
                        .all(|s| matches!(s.status, StepStatus::Completed(_))),
                    || op_err(id, "completed with an unfinished step"),
                )?;
                ensure_steers_consumed(id, op)?;
            }
            Transition::OperationFailed {
                operation_id: id, ..
            } => {
                self.active_pending(id)?;
            }
            Transition::OperationCancelled {
                operation_id: id,
                checkpoint,
            } => {
                let op = self.pending_op(id)?;
                if checkpoint.is_some() {
                    self.ensure_prior_terminal(id)?;
                } else {
                    ensure(!op.cancellation_requires_checkpoint(), || {
                        inv(format!(
                            "started operation `{id}` was cancelled without a checkpoint"
                        ))
                    })?;
                }
            }
            Transition::CheckpointCommitted { .. } => {
                if let Some((pid, _)) = self.first_pending_operation() {
                    return Err(inv(format!(
                        "standalone checkpoint effect crossed pending operation `{pid}`"
                    )));
                }
            }
        }
        Ok(())
    }

    fn op_mut(&mut self, id: &str) -> &mut OperationState {
        Arc::make_mut(
            self.operations
                .get_mut(id)
                .expect("validated operation exists"),
        )
    }

    fn apply(&mut self, rev: u64, entry: Transition) -> Result<()> {
        match entry {
            Transition::ExecutionAdvanced {
                operation_id: id,
                continuation,
            } => {
                let op = self.op_mut(&id);
                op.continuation = Some(continuation);
                op.retire_steps();
            }
            Transition::OperationAccepted {
                operation_id: id,
                input,
            } => {
                self.operations.insert(
                    id,
                    Arc::new(OperationState {
                        steer_receipts: OrdMap::new(),
                        continuation: None,
                        retired_model_calls: 0,
                        retired_steers: 0,
                        input,
                        status: OperationStatus::Pending,
                        steps: BTreeMap::new(),
                        steers: Vector::new(),
                        steered: SealedSteers::default(),
                        accepted_order: rev,
                    }),
                );
            }
            Transition::StepStarted {
                operation_id: id,
                step_id,
                kind,
                input,
            } => {
                let op = self.op_mut(&id);
                match op.steps.get_mut(&step_id) {
                    Some(s) => s.attempts += 1,
                    None => {
                        op.steps.insert(
                            step_id,
                            StepState {
                                kind,
                                input,
                                status: StepStatus::EffectPending,
                                attempts: 1,
                            },
                        );
                    }
                }
            }
            Transition::StepCompleted {
                operation_id: id,
                step_id,
                output,
            } => {
                self.op_mut(&id)
                    .steps
                    .get_mut(&step_id)
                    .expect("validated")
                    .status = StepStatus::Completed(output);
            }
            Transition::SteerAccepted {
                operation_id: id,
                steer_index: si,
                accepted_after_model_call_index: after,
                mut input,
                input_key,
                message_id: mid,
            } => {
                let mut staged = Vec::new();
                input.stage(&mut staged);
                let inline = self.inline_steers;
                let op = self.op_mut(&id);
                let seals = op.steered.count > 0
                    || (!inline
                        && op.retired_steers == 0
                        && op.steers.is_empty()
                        && op.steer_receipts.is_empty());
                if seals {
                    let slot = EncodedPayload::encode(&SealedSteer {
                        message_id: mid.clone(),
                        input: input.reference(),
                        input_key: input_key.clone(),
                        accepted_after_model_call_index: after,
                    })?;
                    seal_page(&mut op.steered.levels, &mut staged, slot)?;
                    op.steered.count = op
                        .steered
                        .count
                        .checked_add(1)
                        .ok_or_else(|| op_err(&id, "exceeded the steer counter range"))?;
                    op.steered.loaded = true;
                }
                if let Some(m) = &mid {
                    let input_key = input_key.unwrap_or_else(|| input.key().to_owned());
                    op.steer_receipts.insert(
                        m.clone(),
                        IdentifiedSteerReceipt {
                            input_key,
                            index: si,
                            withdrawn: false,
                        },
                    );
                }
                op.steers.push_back(SteerState {
                    message_id: mid,
                    input,
                    accepted_after_model_call_index: after,
                    model_call_index: None,
                });
                self.staged.extend(staged);
            }
            Transition::SteerBound {
                operation_id: id,
                steer_index: si,
                model_call_index: mc,
            } => {
                let op = self.op_mut(&id);
                let pos = op.steer_pos(si).expect("validated");
                op.steers[pos].model_call_index = Some(mc);
            }
            Transition::SteerWithdrawn {
                operation_id: id, ..
            } => {
                let op = self.op_mut(&id);
                if let Some(latest) = (0..op.steered.count)
                    .rev()
                    .find(|p| !op.steered.withdrawn.contains(p))
                {
                    op.steered.withdrawn.push(latest);
                }
                if let Some(s) = op.steers.pop_back()
                    && let Some(m) = s.message_id
                    && let Some(r) = op.steer_receipts.get_mut(&m)
                {
                    r.withdrawn = true;
                }
            }
            Transition::OperationCompleted {
                operation_id: id,
                checkpoint: cp,
                output,
            } => {
                self.op_mut(&id).settle(OperationStatus::Completed {
                    checkpoint: cp.clone(),
                    output,
                });
                self.latest_checkpoint = Some((rev, cp));
            }
            Transition::OperationFailed {
                operation_id: id,
                checkpoint: cp,
                error,
            } => {
                self.op_mut(&id).settle(OperationStatus::Failed {
                    checkpoint: cp.clone(),
                    error,
                });
                self.latest_checkpoint = Some((rev, cp));
            }
            Transition::OperationCancelled {
                operation_id: id,
                checkpoint: cp,
            } => {
                self.op_mut(&id).settle(OperationStatus::Cancelled {
                    checkpoint: cp.clone(),
                });
                if let Some(cp) = cp {
                    self.latest_checkpoint = Some((rev, cp));
                }
            }
            Transition::CheckpointCommitted { checkpoint } => {
                self.latest_checkpoint = Some((rev, checkpoint));
            }
        }
        Ok(())
    }

    fn pending_op(&self, id: &str) -> Result<&OperationState> {
        let op = self
            .operation(id)
            .ok_or_else(|| op_err(id, "was not accepted"))?;
        ensure(!op.status.is_terminal(), || {
            inv(format!("terminal operation `{id}` was changed"))
        })?;
        ensure(op.steers_loaded(), || {
            op_err(id, "was changed before its sealed steers were loaded")
        })?;
        Ok(op)
    }

    fn ensure_prior_terminal(&self, id: &str) -> Result<()> {
        let op = self
            .operation(id)
            .ok_or_else(|| op_err(id, "was not accepted"))?;
        if let Some((pid, _)) = self.operations.iter().find(|(cid, c)| {
            c.accepted_order < op.accepted_order && !c.status.is_terminal() && cid.as_str() != id
        }) {
            return Err(op_err(id, format_args!("completed before `{pid}`")));
        }
        Ok(())
    }
}

fn validate_sealed(id: &str, op: &OperationState, through: u64, key: Option<&str>) -> Result<()> {
    validate_operation(id, op, through)?;
    ensure(op.status.is_terminal(), || match key {
        Some(k) => inv(format!(
            "sealed receipt page {k} holds unfinished operation `{id}`"
        )),
        None => inv(format!(
            "a sealed receipt page holds unfinished operation `{id}`"
        )),
    })
}

fn validate_operation(id: &str, op: &OperationState, rev: u64) -> Result<()> {
    nonempty(id, "operation ID")?;
    ensure(op.accepted_order > 0 && op.accepted_order <= rev, || {
        op_err(id, "has an invalid compacted acceptance order")
    })?;
    ensure(
        !(op.status.is_terminal() && op.continuation.is_some()),
        || inv("terminal operation retained active execution state"),
    )?;
    ensure(
        !(!op.status.is_terminal() && op.retired_model_calls != 0 && op.continuation.is_none()),
        || inv("retired model batches have no current conversation"),
    )?;
    for (sid, s) in &op.steps {
        nonempty(sid, "step ID")?;
        nonempty(&s.kind, "step kind")?;
        ensure(s.attempts != 0, || {
            step_err(id, sid, "has no committed start")
        })?;
    }
    let st = &op.steered;
    ensure(
        st.is_empty()
            || (!op.status.is_terminal()
                && !st.levels.iter().all(Vec::is_empty)
                && !st.withdrawn.iter().any(|p| *p >= st.count)
                && (st.loaded || (op.steers.is_empty() && op.steer_receipts.is_empty()))),
        || op_err(id, "has invalid sealed steers"),
    )?;
    let (mut prev, mut unbound) = (None, false);
    for (off, s) in op.steers.iter().enumerate() {
        let num = off + 1 + op.retired_steers as usize;
        ensure(
            !s.model_call_index
                .is_some_and(|i| i <= s.accepted_after_model_call_index),
            || steer_err(id, num, "has an invalid model boundary"),
        )?;
        match s.model_call_index {
            Some(cur) => {
                ensure(!unbound, || {
                    steer_err(id, num, "was bound after an unbound steer")
                })?;
                ensure(!prev.is_some_and(|p| cur < p), || {
                    steer_err(id, num, "moved before an earlier steer")
                })?;
                prev = Some(cur);
            }
            None => unbound = true,
        }
    }
    if matches!(op.status, OperationStatus::Completed { .. }) {
        ensure_steers_consumed(id, op)?;
    }
    ensure(
        !(matches!(op.status, OperationStatus::Cancelled { checkpoint: None })
            && op.cancellation_requires_checkpoint()),
        || {
            inv(format!(
                "started operation `{id}` was cancelled without a checkpoint"
            ))
        },
    )
}

fn ensure_steers_consumed(id: &str, op: &OperationState) -> Result<()> {
    for (off, s) in op.steers.iter().enumerate() {
        let si = off + 1 + op.retired_steers as usize;
        let mc = s
            .model_call_index
            .ok_or_else(|| op_err(id, format_args!("completed with unbound steer {si}")))?;
        let sid = format!("model-{mc}");
        let ok = mc <= op.retired_model_calls
            || op.steps.get(&sid).is_some_and(|st| {
                st.kind == "model_call" && matches!(st.status, StepStatus::Completed(_))
            });
        ensure(ok, || {
            op_err(
                id,
                format_args!("completed before steer {si} was consumed by `{sid}`"),
            )
        })?;
    }
    Ok(())
}

impl Transition {
    fn operation_id(&self) -> Option<&str> {
        match self {
            Self::ExecutionAdvanced { operation_id, .. }
            | Self::OperationAccepted { operation_id, .. }
            | Self::StepStarted { operation_id, .. }
            | Self::StepCompleted { operation_id, .. }
            | Self::SteerAccepted { operation_id, .. }
            | Self::SteerBound { operation_id, .. }
            | Self::SteerWithdrawn { operation_id, .. }
            | Self::OperationCompleted { operation_id, .. }
            | Self::OperationFailed { operation_id, .. }
            | Self::OperationCancelled { operation_id, .. } => Some(operation_id),
            Self::CheckpointCommitted { .. } => None,
        }
    }
}

fn nonempty(v: &str, name: &str) -> Result<()> {
    ensure(!v.trim().is_empty(), || {
        inv(format!("{name} must not be empty"))
    })
}
