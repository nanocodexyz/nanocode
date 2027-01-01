use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
};

use nanocode_hedge::HedgeOutcome;
use nanocode_platform::Instant;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::client::{
    AgentEventKind as EventKind, ContentItem, EventSink, MessagePhase, MessageRole,
    ResponseEvent as Resp, ResponseItem, ResponseItemId, ResponsesError,
    attempt::ResponsesObserver,
    events::TextDeltaRef,
    monotonic_now_ns,
    pricing::ServiceTier,
    responses::Usage,
    service_error::ResponsesServiceError as SvcErr,
    socket::{ReceivedText, ResponsesSocket},
    telemetry::{ApiEvent, ApiEventData, elapsed_ns},
    transport::{error::Credentials, freeform::FreeformCalls},
};
use crate::sim::{Mutation, mutated};
use StreamEvent as Ev;

#[derive(Deserialize, Serialize)]
pub struct GenerationOutput {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_model: Option<String>,
    pub status: String,
    pub end_turn: Option<bool>,
    pub final_message: Option<String>,
    pub output_items: Vec<ResponseItem>,
    #[serde(default)]
    pub code_calls: Vec<CodeCall>,
    pub usage: Option<Usage>,
    pub time_to_first_event_ns: u64,
    pub time_to_first_output_ns: Option<u64>,
    #[serde(default)]
    pub pipeline_stats: ResponsePipelineStats,
    #[serde(default)]
    pub timing: ResponseTiming,
    #[serde(default, skip_serializing_if = "HedgeOutcome::unneeded")]
    pub hedge: HedgeOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<ServiceTier>,
}

impl GenerationOutput {
    #[doc(hidden)]
    pub fn restore_derived_fields(&mut self) {
        self.code_calls = code_calls(&self.output_items);
        self.final_message = final_message(&self.output_items);
    }
}

pub struct CompactionOutput {
    pub id: String,
    pub status: String,
    pub item: ResponseItem,
    pub usage: Option<Usage>,
    pub time_to_first_event_ns: u64,
    pub time_to_first_output_ns: Option<u64>,
    pub pipeline_stats: ResponsePipelineStats,
    pub service_tier: Option<ServiceTier>,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ResponseTiming {
    pub queue_ns: Option<u64>,
    pub attempt_started_ns: Option<u64>,
    pub connect_ns: Option<u64>,
    pub encode_ns: Option<u64>,
    pub send_ns: Option<u64>,
    pub request_sent_ns: Option<u64>,
    pub response_headers_ns: Option<u64>,
    pub first_event_ns: Option<u64>,
    pub first_output_ns: Option<u64>,
    pub response_completed_ns: Option<u64>,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ResponsePipelineStats {
    pub event_count: u64,
    pub event_bytes: u64,
    pub receive_wait_duration_ns: u64,
    pub parse_duration_ns: u64,
    pub emit_duration_ns: u64,
    pub decode_duration_ns: u64,
    pub response_forward_duration_ns: u64,
    pub display_delta_emit_duration_ns: u64,
    pub socket_queue_duration_ns: u64,
    pub display_delta_count: u64,
    pub display_delta_bytes: u64,
    pub inter_delta_gap_duration_ns: u64,
    pub inter_delta_gap_max_ns: u64,
    pub inter_delta_stall_50ms_count: u64,
    pub inter_delta_stall_100ms_count: u64,
    pub inter_delta_stall_250ms_count: u64,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct CodeCall {
    pub call_id: String,
    pub name: String,
    pub namespace: Option<String>,
    pub input: String,
    pub kind: CodeCallKind,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeCallKind {
    Custom,
    Function,
    ToolSearch,
}

#[derive(Serialize)]
struct AssistantMessage<'a> {
    model_call_index: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    item_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<MessagePhase>,
    text: Cow<'a, str>,
}

struct AssistantStreamItem {
    item_id: Option<ResponseItemId>,
    phase: Option<MessagePhase>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReasoningPartKind {
    Summary,
    Content,
}

struct ReasoningStreamItem {
    output_index: Option<u32>,
    item_id: ResponseItemId,
    synthetic: bool,
    summary_index: i64,
    cached: Option<(ReasoningPartKind, i64, String)>,
}

struct ReasoningStreamTracker {
    namespace: nanocode_platform::Uuid,
    items: Vec<ReasoningStreamItem>,
    active: Option<usize>,
}

impl ReasoningStreamTracker {
    const fn new(namespace: nanocode_platform::Uuid) -> Self {
        Self {
            namespace,
            items: Vec::new(),
            active: None,
        }
    }

    fn entry(
        &mut self,
        output_index: Option<u32>,
        item_id: Option<&str>,
    ) -> &mut ReasoningStreamItem {
        let raw_id = item_id.filter(|id| !id.is_empty());
        let found = output_index
            .and_then(|idx| self.items.iter().position(|i| i.output_index == Some(idx)))
            .or_else(|| {
                raw_id.and_then(|id| {
                    self.items
                        .iter()
                        .position(|i| !i.synthetic && i.item_id.as_str() == id)
                })
            })
            .or_else(|| {
                (output_index.is_none() && raw_id.is_none())
                    .then_some(self.active)
                    .flatten()
            });
        let pos = if let Some(pos) = found {
            let item = &mut self.items[pos];
            if item.output_index.is_none() {
                item.output_index = output_index;
            }
            if item.synthetic
                && item.cached.is_none()
                && let Some(raw) = raw_id
            {
                item.item_id = ResponseItemId::from(raw);
                item.synthetic = false;
            }
            pos
        } else {
            let slot =
                output_index.unwrap_or_else(|| u32::try_from(self.items.len()).unwrap_or(u32::MAX));
            let (id, synthetic) = match raw_id {
                Some(id) => (ResponseItemId::from(id), false),
                None => {
                    let mut seed = [b'r', b's', 0, 0, 0, 0];
                    seed[2..].copy_from_slice(&slot.to_be_bytes());
                    (
                        ResponseItemId::with_suffix(
                            "rs",
                            nanocode_platform::Uuid::new_v5(&self.namespace, &seed),
                        ),
                        true,
                    )
                }
            };
            self.items.push(ReasoningStreamItem {
                output_index,
                item_id: id,
                synthetic,
                summary_index: 0,
                cached: None,
            });
            self.items.len() - 1
        };
        self.active = Some(pos);
        &mut self.items[pos]
    }

    fn delta_item_id(
        &mut self,
        output_index: Option<u32>,
        item_id: Option<&str>,
        kind: ReasoningPartKind,
        part_index: Option<i64>,
    ) -> &str {
        let item = self.entry(output_index, item_id);
        let idx = match (kind, part_index) {
            (ReasoningPartKind::Summary, Some(idx)) => {
                item.summary_index = idx;
                idx
            }
            (ReasoningPartKind::Summary, None) => item.summary_index,
            (ReasoningPartKind::Content, idx) => idx.unwrap_or(0),
        };
        if item
            .cached
            .as_ref()
            .is_none_or(|(k, i, _)| *k != kind || *i != idx)
        {
            let tag = match kind {
                ReasoningPartKind::Summary => "summary",
                ReasoningPartKind::Content => "content",
            };
            item.cached = Some((kind, idx, format!("{}:{tag}:{idx}", item.item_id.as_str())));
        }
        item.cached
            .as_ref()
            .map_or(item.item_id.as_str(), |(_, _, id)| id.as_str())
    }

    fn finish_item(&mut self, output_index: Option<u32>, item_id: Option<&ResponseItemId>) {
        let raw_id = item_id.map(ResponseItemId::as_str);
        if self.active.is_some_and(|pos| {
            self.items.get(pos).is_some_and(|item| {
                output_index.is_some_and(|idx| item.output_index == Some(idx))
                    || raw_id.is_some_and(|id| !item.synthetic && item.item_id.as_str() == id)
                    || (output_index.is_none() && raw_id.is_none())
            })
        }) {
            self.active = None;
        }
    }
}

struct DoneMessage {
    index: u32,
    item_id: Option<ResponseItemId>,
    phase: Option<MessagePhase>,
    text: String,
}

fn add(slot: &mut u64, delta: u64) {
    *slot = slot.saturating_add(delta);
}

struct StreamTiming {
    started_at: Instant,
    model_started_at: Option<Instant>,
    model_started_ns: Option<u64>,
    first_event_ns: Option<u64>,
    first_output_ns: Option<u64>,
    first_event_model_ns: Option<u64>,
    first_output_model_ns: Option<u64>,
    pipeline: ResponsePipelineStats,
    last_delta_ns: Option<u64>,
}

impl StreamTiming {
    fn new(started_at: Instant, model_started_at: Option<Instant>) -> Self {
        Self {
            started_at,
            model_started_at,
            model_started_ns: model_started_at
                .map(|s| monotonic_now_ns().saturating_sub(elapsed_ns(s))),
            first_event_ns: None,
            first_output_ns: None,
            first_event_model_ns: None,
            first_output_model_ns: None,
            pipeline: ResponsePipelineStats::default(),
            last_delta_ns: None,
        }
    }

    fn model_elapsed_ns(&self) -> Option<u64> {
        self.model_started_at.map(elapsed_ns)
    }

    fn record_display_delta(&mut self, received_ns: u64, bytes: usize) {
        let p = &mut self.pipeline;
        add(&mut p.display_delta_count, 1);
        add(
            &mut p.display_delta_bytes,
            u64::try_from(bytes).unwrap_or(u64::MAX),
        );
        if let Some(prev) = self.last_delta_ns {
            let gap = received_ns.saturating_sub(prev);
            add(&mut p.inter_delta_gap_duration_ns, gap);
            p.inter_delta_gap_max_ns = p.inter_delta_gap_max_ns.max(gap);
            for (slot, threshold) in [
                (&mut p.inter_delta_stall_50ms_count, 50_000_000),
                (&mut p.inter_delta_stall_100ms_count, 100_000_000),
                (&mut p.inter_delta_stall_250ms_count, 250_000_000),
            ] {
                add(slot, u64::from(gap >= threshold));
            }
        }
        self.last_delta_ns = Some(received_ns);
    }

    fn record_first_output(&mut self) {
        if self.first_output_ns.is_none() {
            self.first_output_ns = Some(elapsed_ns(self.started_at));
            self.first_output_model_ns = self.model_elapsed_ns();
        }
    }
}

pub(crate) trait ResponseEventSource {
    async fn next_text(&mut self) -> Result<ReceivedText, ResponsesError>;
    fn try_next_text(&mut self) -> Result<Option<ReceivedText>, ResponsesError>;
}

impl ResponseEventSource for ResponsesSocket {
    async fn next_text(&mut self) -> Result<ReceivedText, ResponsesError> {
        Self::next_text(self).await
    }

    fn try_next_text(&mut self) -> Result<Option<ReceivedText>, ResponsesError> {
        Self::try_next_text(self)
    }
}

struct FreeformEvents<'a, S> {
    source: &'a mut S,
    calls: Option<FreeformCalls>,
}

impl<S: ResponseEventSource> FreeformEvents<'_, S> {
    fn rewrite(&mut self, mut r: ReceivedText) -> ReceivedText {
        if let Some(text) = self.calls.as_mut().and_then(|c| c.rewrite(r.text.as_str())) {
            #[cfg(not(target_family = "wasm"))]
            {
                r.text = text.into();
            }
            #[cfg(target_family = "wasm")]
            {
                r.text = text;
            }
        }
        r
    }
}

impl<S: ResponseEventSource> ResponseEventSource for FreeformEvents<'_, S> {
    async fn next_text(&mut self) -> Result<ReceivedText, ResponsesError> {
        let r = self.source.next_text().await?;
        Ok(self.rewrite(r))
    }

    fn try_next_text(&mut self) -> Result<Option<ReceivedText>, ResponsesError> {
        Ok(self.source.try_next_text()?.map(|r| self.rewrite(r)))
    }
}

pub(crate) struct Primed<'a, S> {
    buffered: VecDeque<ReceivedText>,
    source: &'a mut S,
}

impl<'a, S> Primed<'a, S> {
    pub(crate) const fn new(buffered: VecDeque<ReceivedText>, source: &'a mut S) -> Self {
        Self { buffered, source }
    }
}

impl<S: ResponseEventSource> ResponseEventSource for Primed<'_, S> {
    async fn next_text(&mut self) -> Result<ReceivedText, ResponsesError> {
        match self.buffered.pop_front() {
            Some(r) => Ok(r),
            None => self.source.next_text().await,
        }
    }

    fn try_next_text(&mut self) -> Result<Option<ReceivedText>, ResponsesError> {
        match self.buffered.pop_front() {
            Some(r) => Ok(Some(r)),
            None => self.source.try_next_text(),
        }
    }
}

pub(crate) async fn first_output<S: ResponseEventSource>(
    source: &mut S,
) -> Result<VecDeque<ReceivedText>, ResponsesError> {
    #[derive(Deserialize)]
    struct Item<'a> {
        #[serde(rename = "type", borrow)]
        kind: Cow<'a, str>,
    }
    #[derive(Deserialize)]
    struct Kind<'a> {
        #[serde(borrow)]
        item: Option<Item<'a>>,
        #[serde(rename = "type", borrow)]
        kind: Cow<'a, str>,
    }

    let mut buffered = VecDeque::new();
    loop {
        let received = source.next_text().await?;
        let preamble = serde_json::from_str::<Kind<'_>>(received.text.as_str()).is_ok_and(|e| {
            matches!(&*e.kind, "response.created" | "response.in_progress")
                || e.kind.starts_with("codex.")
                || (matches!(
                    &*e.kind,
                    "response.output_item.added" | "response.output_item.done"
                ) && e.item.is_some_and(|i| i.kind == "reasoning"))
        });
        buffered.push_back(received);
        if !preamble {
            return Ok(buffered);
        }
    }
}

#[derive(Deserialize)]
struct WireEvent<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    output_index: Option<&'a RawValue>,
    #[serde(borrow)]
    delta: Option<&'a RawValue>,
    #[serde(borrow)]
    item: Option<&'a RawValue>,
    #[serde(borrow)]
    response: Option<&'a RawValue>,
    #[serde(borrow)]
    item_id: Option<&'a RawValue>,
    #[serde(borrow)]
    call_id: Option<&'a RawValue>,
    #[serde(borrow)]
    text: Option<&'a RawValue>,
    #[serde(borrow)]
    refusal: Option<&'a RawValue>,
    #[serde(borrow)]
    summary_index: Option<&'a RawValue>,
    #[serde(borrow)]
    content_index: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct Text<'a>(#[serde(borrow)] Cow<'a, str>);

#[derive(Deserialize)]
struct CompletedResponse<'a> {
    id: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default = "completed_status")]
    status: String,
    #[serde(default)]
    end_turn: Option<bool>,
    #[serde(default)]
    incomplete_details: Option<IncompleteDetails>,
    #[serde(default, borrow)]
    output: Option<&'a RawValue>,
    #[serde(default)]
    usage: Option<Usage>,
    #[serde(default, borrow)]
    service_tier: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct IncompleteDetails {
    #[serde(default)]
    reason: Option<Box<str>>,
}

#[derive(Deserialize)]
struct OutputItemHeader<'a> {
    #[serde(default, borrow)]
    id: Option<Cow<'a, str>>,
}

fn completed_status() -> String {
    "completed".to_owned()
}

enum StreamEvent<'a> {
    ItemAdded {
        output_index: Option<u32>,
        item: ResponseItem,
    },
    TextDelta {
        output_index: Option<u32>,
        delta: Cow<'a, str>,
    },
    ReasoningDelta {
        output_index: Option<u32>,
        item_id: Option<Cow<'a, str>>,
        kind: ReasoningPartKind,
        part_index: Option<i64>,
        delta: Cow<'a, str>,
    },
    ReasoningSummaryPartAdded {
        output_index: Option<u32>,
        item_id: Option<Cow<'a, str>>,
        summary_index: i64,
    },
    ToolInputDelta {
        output_index: Option<u32>,
        item_id: Option<Cow<'a, str>>,
        delta: Cow<'a, str>,
    },
    TextDone {
        output_index: Option<u32>,
        text: &'a RawValue,
    },
    PartAdded {
        output_index: Option<u32>,
    },
    ItemDone {
        output_index: Option<u32>,
        item: ResponseItem,
    },
    Completed(CompletedResponse<'a>),
    Failure,
    Other,
}

impl StreamEvent<'_> {
    const fn is_delta(&self) -> bool {
        matches!(
            self,
            Self::TextDelta { .. } | Self::ReasoningDelta { .. } | Self::ToolInputDelta { .. }
        )
    }

    const fn is_output(&self) -> bool {
        matches!(
            self,
            Self::TextDelta { .. }
                | Self::ReasoningDelta { .. }
                | Self::ToolInputDelta { .. }
                | Self::ItemAdded { .. }
                | Self::TextDone { .. }
                | Self::ItemDone { .. }
        )
    }
}

type DecodedEvent<'a> = (StreamEvent<'a>, Option<Resp>);

fn required<'a, T: Deserialize<'a>>(
    v: Option<&'a RawValue>,
    f: &'static str,
) -> Result<T, serde_json::Error> {
    let v = v.ok_or_else(|| <serde_json::Error as serde::de::Error>::missing_field(f))?;
    serde_json::from_str(v.get())
}

fn required_text<'a>(
    v: Option<&'a RawValue>,
    f: &'static str,
) -> Result<Cow<'a, str>, serde_json::Error> {
    let v = v.ok_or_else(|| <serde_json::Error as serde::de::Error>::missing_field(f))?;
    match v.get().strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        Some(s) if !s.bytes().any(|b| b == b'\\' || b < b' ') => Ok(Cow::Borrowed(s)),
        _ => serde_json::from_str::<Text<'_>>(v.get()).map(|t| t.0),
    }
}

fn opt<'a, T: Deserialize<'a>>(v: Option<&'a RawValue>) -> Result<Option<T>, serde_json::Error> {
    v.map(|v| serde_json::from_str(v.get())).transpose()
}

fn opt_flat<'a, T: Deserialize<'a>>(
    v: Option<&'a RawValue>,
) -> Result<Option<T>, serde_json::Error> {
    Ok(opt::<Option<T>>(v)?.flatten())
}

fn opt_str<'a>(v: Option<&'a RawValue>) -> Result<Option<Cow<'a, str>>, serde_json::Error> {
    Ok(opt_flat::<Text<'_>>(v)?.map(|t| t.0))
}

fn completed_ev<'a>(c: CompletedResponse<'a>, responses: bool) -> DecodedEvent<'a> {
    let r = responses.then(|| Resp::Completed {
        usage: c.usage.clone(),
        end_turn: c.end_turn,
    });
    (Ev::Completed(c), r)
}

fn decode_wire_event(raw: &str, responses: bool) -> Result<DecodedEvent<'_>, serde_json::Error> {
    let e = serde_json::from_str::<WireEvent<'_>>(raw)?;
    Ok(match e.kind.as_ref() {
        "response.output_text.delta" | "response.refusal.delta" => {
            let delta = required_text(e.delta, "delta")?;
            let r = responses.then(|| Resp::OutputTextDelta(delta.clone().into_owned()));
            (
                Ev::TextDelta {
                    output_index: opt(e.output_index)?,
                    delta,
                },
                r,
            )
        }
        k @ ("response.reasoning_summary_text.delta"
        | "response.reasoning_summary.delta"
        | "response.reasoning_text.delta") => {
            let delta = required_text(e.delta, "delta")?;
            let (kind, part_index) = if k == "response.reasoning_text.delta" {
                (
                    ReasoningPartKind::Content,
                    opt_flat::<i64>(e.content_index)?,
                )
            } else {
                (
                    ReasoningPartKind::Summary,
                    opt_flat::<i64>(e.summary_index)?,
                )
            };
            let r = match k {
                "response.reasoning_summary_text.delta" => {
                    responses.then(|| Resp::ReasoningSummaryDelta {
                        delta: delta.clone().into_owned(),
                        summary_index: part_index.unwrap_or(0),
                    })
                }
                "response.reasoning_summary.delta" => {
                    part_index.filter(|_| responses).map(|summary_index| {
                        Resp::ReasoningSummaryDelta {
                            delta: delta.clone().into_owned(),
                            summary_index,
                        }
                    })
                }
                _ => responses.then(|| Resp::ReasoningContentDelta {
                    delta: delta.clone().into_owned(),
                    content_index: part_index.unwrap_or(0),
                }),
            };
            (
                Ev::ReasoningDelta {
                    output_index: opt_flat(e.output_index)?,
                    item_id: opt_str(e.item_id)?,
                    kind,
                    part_index,
                    delta,
                },
                r,
            )
        }
        k @ ("response.output_item.added" | "response.output_item.done") => {
            let item = required::<ResponseItem>(e.item, "item")?;
            let output_index = opt(e.output_index)?;
            if k == "response.output_item.added" {
                let r = responses.then(|| Resp::OutputItemAdded(item.clone()));
                (Ev::ItemAdded { output_index, item }, r)
            } else {
                let r = responses.then(|| Resp::OutputItemDone(item.clone()));
                (Ev::ItemDone { output_index, item }, r)
            }
        }
        "response.completed" => completed_ev(required(e.response, "response")?, responses),
        "response.function_call_arguments.delta" => (
            Ev::ToolInputDelta {
                output_index: opt(e.output_index)?,
                item_id: opt::<Text<'_>>(e.item_id)?.map(|t| t.0),
                delta: required_text(e.delta, "delta")?,
            },
            None,
        ),
        "response.custom_tool_call_input.delta" => {
            let delta = required_text(e.delta, "delta")?;
            let item_id = opt::<Text<'_>>(e.item_id)?.map(|t| t.0);
            let call_id = opt::<String>(e.call_id)?;
            let r = responses
                .then(|| {
                    Some(Resp::ToolCallInputDelta {
                        item_id: item_id
                            .as_deref()
                            .map(str::to_owned)
                            .or_else(|| call_id.clone())?,
                        call_id,
                        delta: delta.clone().into_owned(),
                    })
                })
                .flatten();
            (
                Ev::ToolInputDelta {
                    output_index: opt(e.output_index)?,
                    item_id,
                    delta,
                },
                r,
            )
        }
        "response.content_part.added" => (
            Ev::PartAdded {
                output_index: opt(e.output_index)?,
            },
            None,
        ),
        k @ ("response.output_text.done" | "response.refusal.done") => {
            let (raw_t, f) = if k == "response.refusal.done" {
                (e.refusal, "refusal")
            } else {
                (e.text, "text")
            };
            (
                Ev::TextDone {
                    output_index: opt(e.output_index)?,
                    text: required(raw_t, f)?,
                },
                None,
            )
        }
        "response.reasoning_summary_text.done" => {
            let item_id = required::<String>(e.item_id, "item_id")?;
            let text = required::<Text<'_>>(e.text, "text")?.0.into_owned();
            let summary_index = opt(e.summary_index)?.unwrap_or(0);
            (
                Ev::Other,
                responses.then(|| Resp::ReasoningSummaryDone {
                    item_id,
                    text,
                    summary_index,
                }),
            )
        }
        "response.reasoning_summary_part.added" => {
            let summary_index = opt_flat::<i64>(e.summary_index)?.unwrap_or(0);
            (
                Ev::ReasoningSummaryPartAdded {
                    output_index: opt_flat(e.output_index)?,
                    item_id: opt_str(e.item_id)?,
                    summary_index,
                },
                responses.then_some(Resp::ReasoningSummaryPartAdded { summary_index }),
            )
        }
        "response.created" => (Ev::Other, responses.then_some(Resp::Created)),
        "response.incomplete" => {
            let interrupted = e
                .response
                .and_then(|r| serde_json::from_str::<CompletedResponse<'_>>(r.get()).ok())
                .filter(|c| {
                    c.incomplete_details
                        .as_ref()
                        .and_then(|d| d.reason.as_deref())
                        == Some("interrupted")
                });
            match interrupted {
                Some(mut c) => {
                    c.end_turn = Some(false);
                    completed_ev(c, responses)
                }
                None => (Ev::Failure, None),
            }
        }
        "response.failed" | "error" => (Ev::Failure, None),
        _ => (Ev::Other, None),
    })
}

struct ReceivedEvent<'a> {
    raw: &'a str,
    decoded: Result<DecodedEvent<'a>, ResponsesError>,
    decoded_ns: u64,
}

fn decode_received<'a>(
    received: &'a ReceivedText,
    started_ns: u64,
    timing: &mut StreamTiming,
    responses: bool,
) -> Result<ReceivedEvent<'a>, ResponsesError> {
    let text = received.text.as_str();
    let p = &mut timing.pipeline;
    add(&mut p.event_count, 1);
    add(
        &mut p.socket_queue_duration_ns,
        started_ns.saturating_sub(received.received_ns),
    );
    add(
        &mut p.event_bytes,
        u64::try_from(text.len()).unwrap_or(u64::MAX),
    );
    let raw = text.trim_matches([' ', '\t', '\n', '\r']);
    let decoded = match decode_wire_event(raw, responses) {
        Ok(d) => Ok(d),
        Err(source) if source.is_syntax() || source.is_eof() => {
            return Err(ResponsesError::InvalidJson(source));
        }
        Err(source) => Err(ResponsesError::InvalidPayload {
            source,
            event: raw.to_owned(),
        }),
    };
    let decoded_ns = monotonic_now_ns();
    add(
        &mut timing.pipeline.decode_duration_ns,
        decoded_ns.saturating_sub(started_ns),
    );
    if timing.first_event_ns.is_none() {
        timing.first_event_ns = Some(elapsed_ns(timing.started_at));
        timing.first_event_model_ns = timing.model_elapsed_ns();
    }
    Ok(ReceivedEvent {
        raw,
        decoded,
        decoded_ns,
    })
}

struct EventContext<'a> {
    transport: &'static str,
    observer: &'a ResponsesObserver,
    credentials: &'a Credentials,
    phase: &'static str,
    call_index: u32,
}

#[derive(Clone, Copy)]
struct Published {
    api_event_seq: u64,
    ready_ns: u64,
}

async fn publish_received<'a>(
    ctx: &EventContext<'_>,
    received: &ReceivedText,
    event: ReceivedEvent<'a>,
    timing: &mut StreamTiming,
) -> Result<(StreamEvent<'a>, Published), SvcErr> {
    let failure = matches!(&event.decoded, Ok((Ev::Failure, _)));
    let traced = nanocode_trace::enabled!(target: "nanocode_codex", nanocode_trace::Level::TRACE);
    let raw_event = if failure || traced || ctx.observer.raw_api_events {
        ctx.credentials.redact(event.raw)
    } else {
        Cow::Borrowed(event.raw)
    };
    if traced {
        nanocode_trace::trace!(
            target: "nanocode_codex",
            direction = "inbound",
            transport = ctx.transport,
            phase = ctx.phase,
            model.call_index = ctx.call_index,
            api.event = %raw_event,
            "OpenAI Responses API event"
        );
    }
    let api_event_seq = ctx.observer.events.emit_with_source_sequence(
        EventKind::ApiEvent,
        ApiEvent {
            direction: "inbound",
            transport: ctx.transport,
            phase: ctx.phase,
            model_call_index: Some(ctx.call_index),
            event: ApiEventData::Received(&raw_event),
        },
        Some(received.received_ns),
    )?;
    let emitted_ns = monotonic_now_ns();
    add(
        &mut timing.pipeline.emit_duration_ns,
        emitted_ns.saturating_sub(event.decoded_ns),
    );
    let (stream_event, response) = event.decoded?;
    if failure {
        return Err(SvcErr::from(ResponsesError::api_event_received(
            raw_event.into_owned(),
            received.retry_receipt,
        ))
        .with_connection_renewal(timing.pipeline.event_count == 1));
    }
    let mut ready_ns = emitted_ns;
    if let Some(response) = response {
        ctx.observer.emit_response(response).await;
        ready_ns = monotonic_now_ns();
        add(
            &mut timing.pipeline.response_forward_duration_ns,
            ready_ns.saturating_sub(emitted_ns),
        );
    }
    if stream_event.is_output() {
        timing.record_first_output();
    }
    Ok((
        stream_event,
        Published {
            api_event_seq,
            ready_ns,
        },
    ))
}

async fn wait_next_text<S: ResponseEventSource>(
    source: &mut S,
    timing: &mut StreamTiming,
) -> Result<(ReceivedText, u64), ResponsesError> {
    let wait_started_ns = monotonic_now_ns();
    let received = source.next_text().await?;
    let started_ns = monotonic_now_ns();
    add(
        &mut timing.pipeline.receive_wait_duration_ns,
        started_ns.saturating_sub(wait_started_ns),
    );
    Ok((received, started_ns))
}

fn synthetic_msg_id(ns: &nanocode_platform::Uuid, index: u32) -> ResponseItemId {
    ResponseItemId::with_suffix(
        "msg",
        nanocode_platform::Uuid::new_v5(ns, &index.to_be_bytes()),
    )
}

fn assistant_entry<'a>(
    known: &'a mut HashMap<u32, AssistantStreamItem>,
    index: u32,
    ns: &nanocode_platform::Uuid,
) -> &'a AssistantStreamItem {
    known.entry(index).or_insert_with(|| AssistantStreamItem {
        item_id: Some(synthetic_msg_id(ns, index)),
        phase: None,
    })
}

fn text_delta<'a>(
    model_call_index: u32,
    item_id: Option<&'a str>,
    phase: Option<MessagePhase>,
    text: Cow<'a, str>,
) -> TextDeltaRef<'a> {
    TextDeltaRef {
        model_call_index,
        item_id: item_id.map(Cow::Borrowed),
        call_id: None,
        tool: None,
        phase,
        text,
        model_elapsed_ns: None,
    }
}

fn flush_err<T, E: Into<SvcErr>>(
    res: Result<T, E>,
    events: &EventSink,
    timing: &mut StreamTiming,
) -> Result<T, SvcErr> {
    match res {
        Ok(v) => Ok(v),
        Err(e) => {
            flush_display_deltas(events, timing)?;
            Err(e.into())
        }
    }
}

fn emit_assistant_msg(
    events: &EventSink,
    call_index: u32,
    item_id: Option<&str>,
    phase: Option<MessagePhase>,
    text: Cow<'_, str>,
) -> Result<(), SvcErr> {
    events.emit(
        EventKind::AssistantMessage,
        AssistantMessage {
            model_call_index: call_index,
            item_id,
            phase,
            text,
        },
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn receive<S: ResponseEventSource>(
    source: &mut S,
    freeform: Option<FreeformCalls>,
    transport: &'static str,
    observer: &ResponsesObserver,
    credentials: &Credentials,
    call_index: u32,
    started_at: Instant,
    model_started_at: Option<Instant>,
) -> Result<GenerationOutput, SvcErr> {
    let source = &mut FreeformEvents {
        source,
        calls: freeform,
    };
    let mut done_items = Vec::with_capacity(2);
    let mut assistant_items = HashMap::new();
    let mut tool_items = HashMap::new();
    let mut assistant_texts = HashMap::<u32, (Option<MessagePhase>, String)>::new();
    let mut done_texts = HashMap::<u32, String>::new();
    let mut done_message = None::<DoneMessage>;
    let item_ns = nanocode_platform::uuid_v4();
    let mut reasoning = ReasoningStreamTracker::new(item_ns);
    let mut timing = StreamTiming::new(started_at, model_started_at);
    let ctx = EventContext {
        transport,
        observer,
        credentials,
        phase: "generation",
        call_index,
    };
    let responses = observer.wants_responses();
    let events = &observer.events;

    loop {
        #[cfg(not(target_family = "wasm"))]
        {
            if !nanocode_executor::coop::has_budget_remaining() {
                flush_display_deltas(events, &mut timing)?;
            }
            nanocode_executor::coop::consume_budget().await;
        }
        let (received, started_ns) = match flush_err(source.try_next_text(), events, &mut timing)? {
            Some(r) => (r, monotonic_now_ns()),
            None => {
                flush_display_deltas(events, &mut timing)?;
                wait_next_text(source, &mut timing).await?
            }
        };
        let event = flush_err(
            decode_received(&received, started_ns, &mut timing, responses),
            events,
            &mut timing,
        )?;
        if !matches!(&event.decoded, Ok((d, _)) if d.is_delta()) {
            flush_display_deltas(events, &mut timing)?;
        }
        if let Ok((decoded, _)) = &event.decoded
            && let Some(msg) = done_message.take()
        {
            match decoded {
                Ev::Failure | Ev::Other => done_message = Some(msg),
                Ev::PartAdded { output_index } if output_index.unwrap_or(0) == msg.index => {
                    done_texts.insert(msg.index, msg.text);
                }
                _ => {
                    emit_assistant_msg(
                        events,
                        call_index,
                        msg.item_id.as_deref(),
                        msg.phase,
                        Cow::Borrowed(&msg.text),
                    )?;
                    assistant_texts.insert(msg.index, (msg.phase, msg.text));
                }
            }
        }
        let (event, published) = flush_err(
            publish_received(&ctx, &received, event, &mut timing).await,
            events,
            &mut timing,
        )?;
        match event {
            Ev::ItemAdded {
                output_index,
                mut item,
            } => {
                if let ResponseItem::Reasoning { id, .. } = &item {
                    reasoning.entry(output_index, id.as_deref());
                    continue;
                }
                let Some(idx) = output_index else { continue };
                normalize_stream_item(&mut item, idx, &item_ns, &mut assistant_items);
                if let Some((tool, input)) = ToolStreamItem::of(&item) {
                    if !observer.tool_input_deltas {
                        continue;
                    }
                    if !input.is_empty() {
                        emit_display_delta(
                            events,
                            &mut timing,
                            EventKind::ToolInputDelta,
                            tool.delta(call_index, Cow::Borrowed(input)),
                            &received,
                            published,
                        )?;
                    }
                    tool_items.insert(idx, tool);
                } else if let ResponseItem::Message {
                    id,
                    role: MessageRole::Assistant,
                    phase,
                    ..
                } = item
                {
                    assistant_items.insert(idx, AssistantStreamItem { item_id: id, phase });
                }
            }
            Ev::TextDelta {
                output_index,
                delta,
            } => {
                let item =
                    assistant_entry(&mut assistant_items, output_index.unwrap_or(0), &item_ns);
                emit_display_delta(
                    events,
                    &mut timing,
                    EventKind::AssistantDelta,
                    text_delta(call_index, item.item_id.as_deref(), item.phase, delta),
                    &received,
                    published,
                )?;
            }
            Ev::ReasoningSummaryPartAdded {
                output_index,
                item_id,
                summary_index,
            } => {
                if !mutated(Mutation::ReasoningSummaryPartIdDropped) {
                    reasoning
                        .entry(output_index, item_id.as_deref())
                        .summary_index = summary_index;
                }
            }
            Ev::ReasoningDelta {
                output_index,
                item_id,
                kind,
                part_index,
                delta,
            } => {
                let part_id = (!mutated(Mutation::ReasoningSummaryPartIdDropped)).then(|| {
                    reasoning.delta_item_id(output_index, item_id.as_deref(), kind, part_index)
                });
                emit_display_delta(
                    events,
                    &mut timing,
                    EventKind::ReasoningSummaryDelta,
                    text_delta(call_index, part_id, None, delta),
                    &received,
                    published,
                )?;
            }
            Ev::ToolInputDelta {
                output_index,
                item_id,
                delta,
            } => {
                let tool = output_index.and_then(|i| tool_items.get(&i)).or_else(|| {
                    let id = item_id.as_deref()?;
                    tool_items
                        .values()
                        .find(|t| t.item_id.as_deref() == Some(id))
                });
                if let Some(tool) = tool {
                    emit_display_delta(
                        events,
                        &mut timing,
                        EventKind::ToolInputDelta,
                        tool.delta(call_index, delta),
                        &received,
                        published,
                    )?;
                }
            }
            Ev::TextDone { output_index, text } => {
                let index = output_index.unwrap_or(0);
                let text = serde_json::from_str::<Text<'_>>(text.get())
                    .map_err(|source| ResponsesError::InvalidPayload {
                        source,
                        event: text.get().to_owned(),
                    })?
                    .0;
                let item = assistant_entry(&mut assistant_items, index, &item_ns);
                let mut done = done_texts.remove(&index).unwrap_or_default();
                done.push_str(&text);
                done_message = Some(DoneMessage {
                    index,
                    item_id: item.item_id.clone(),
                    phase: item.phase,
                    text: done,
                });
            }
            Ev::ItemDone {
                output_index,
                mut item,
            } => {
                if let ResponseItem::Reasoning { id, .. } = &item {
                    reasoning.finish_item(output_index, id.as_ref());
                }
                let idx = output_index.unwrap_or(done_items.len() as u32);
                normalize_stream_item(&mut item, idx, &item_ns, &mut assistant_items);
                done_texts.remove(&idx);
                if !emitted_message(&item, assistant_texts.remove(&idx)) {
                    emit_assistant_item(events, call_index, &item)?;
                }
                done_items.push(item);
            }
            Ev::Completed(resp) => {
                let emitted_ids: HashSet<_> =
                    done_items.iter().filter_map(|i| i.id().cloned()).collect();
                let mut output_items = completed_output(resp.output, done_items)?;
                for (i, item) in output_items.iter_mut().enumerate() {
                    normalize_stream_item(item, i as u32, &item_ns, &mut assistant_items);
                    if item.id().is_some_and(|id| !emitted_ids.contains(id))
                        && !emitted_message(item, assistant_texts.remove(&(i as u32)))
                    {
                        emit_assistant_item(events, call_index, item)?;
                    }
                }
                let code_calls = code_calls(&output_items);
                let final_message = final_message(&output_items);
                return Ok(GenerationOutput {
                    id: resp.id,
                    reported_model: resp.model,
                    status: resp.status,
                    end_turn: resp.end_turn,
                    final_message,
                    output_items,
                    code_calls,
                    usage: resp.usage,
                    time_to_first_event_ns: timing.first_event_ns.unwrap_or_default(),
                    time_to_first_output_ns: timing.first_output_ns,
                    pipeline_stats: timing.pipeline,
                    timing: ResponseTiming {
                        first_event_ns: timing.first_event_model_ns,
                        first_output_ns: timing.first_output_model_ns,
                        response_completed_ns: timing.model_elapsed_ns(),
                        ..ResponseTiming::default()
                    },
                    hedge: HedgeOutcome::Unneeded,
                    service_tier: resp
                        .service_tier
                        .as_deref()
                        .and_then(ServiceTier::from_reported),
                });
            }
            Ev::PartAdded { .. } | Ev::Failure | Ev::Other => {}
        }
    }
}

fn completed_output(
    output: Option<&RawValue>,
    done_items: Vec<ResponseItem>,
) -> Result<Vec<ResponseItem>, ResponsesError> {
    let Some(output) = output else {
        return Ok(done_items);
    };
    let invalid = |source| ResponsesError::InvalidPayload {
        source,
        event: output.get().to_owned(),
    };
    let headers: Vec<OutputItemHeader<'_>> = serde_json::from_str(output.get()).map_err(invalid)?;
    let streamed = headers.len() == done_items.len()
        && headers.iter().zip(&done_items).all(|(h, item)| {
            h.id.as_deref()
                .is_some_and(|id| item.id().is_some_and(|iid| iid.as_str() == id))
        });
    if headers.is_empty() || streamed {
        return Ok(done_items);
    }
    serde_json::from_str(output.get()).map_err(invalid)
}

struct ToolStreamItem {
    item_id: Option<String>,
    call_id: String,
    tool: String,
}

impl ToolStreamItem {
    fn of(item: &ResponseItem) -> Option<(Self, &str)> {
        let (id, call_id, name, namespace, input) = match item {
            ResponseItem::FunctionCall {
                id,
                call_id,
                name,
                namespace,
                arguments: input,
                ..
            }
            | ResponseItem::CustomToolCall {
                id,
                call_id,
                name,
                namespace,
                input,
                ..
            } => (id, call_id, name, namespace, input),
            _ => return None,
        };
        Some((
            Self {
                item_id: id.as_deref().map(str::to_owned),
                call_id: call_id.to_string(),
                tool: qualified_tool_name(name, namespace.as_deref()),
            },
            input,
        ))
    }

    fn delta<'a>(&'a self, call_index: u32, text: Cow<'a, str>) -> TextDeltaRef<'a> {
        TextDeltaRef {
            call_id: Some(Cow::Borrowed(&self.call_id)),
            tool: Some(Cow::Borrowed(&self.tool)),
            ..text_delta(call_index, None, None, text)
        }
    }
}

#[must_use]
pub fn qualified_tool_name(name: &str, namespace: Option<&str>) -> String {
    let Some(ns) = call_namespace(namespace) else {
        return name.to_owned();
    };
    if ns.ends_with('_') || name.starts_with('_') {
        format!("{ns}{name}")
    } else {
        format!("{ns}__{name}")
    }
}

fn call_namespace(namespace: Option<&str>) -> Option<&str> {
    namespace.filter(|ns| *ns != crate::client::responses::DEFAULT_FUNCTION_NAMESPACE)
}

fn emit_display_delta(
    events: &EventSink,
    timing: &mut StreamTiming,
    kind: EventKind,
    mut delta: TextDeltaRef<'_>,
    received: &ReceivedText,
    published: Published,
) -> Result<(), SvcErr> {
    let payload_bytes = delta.text.len();
    timing.record_display_delta(received.received_ns, payload_bytes);
    delta.model_elapsed_ns = timing
        .model_started_ns
        .map(|s| published.ready_ns.saturating_sub(s));
    events.emit_text_delta(kind, delta, Some(received.received_ns))?;
    let emitted_ns = monotonic_now_ns();
    add(
        &mut timing.pipeline.display_delta_emit_duration_ns,
        emitted_ns.saturating_sub(published.ready_ns),
    );
    nanocode_trace::trace!(
        target: "nanocode_stream_timing",
        stage = "api_delta_emitted",
        request.id = events.request_id(),
        event.kind = ?kind,
        source.api.event.seq = published.api_event_seq,
        payload.bytes = payload_bytes,
        socket_to_agent_emit_ns = emitted_ns.saturating_sub(received.received_ns),
        "Responses display delta entered the agent event stream"
    );
    Ok(())
}

fn flush_display_deltas(events: &EventSink, timing: &mut StreamTiming) -> Result<(), SvcErr> {
    let started = monotonic_now_ns();
    events.flush_deltas()?;
    add(
        &mut timing.pipeline.display_delta_emit_duration_ns,
        monotonic_now_ns().saturating_sub(started),
    );
    Ok(())
}

fn normalize_stream_item(
    item: &mut ResponseItem,
    index: u32,
    ns: &nanocode_platform::Uuid,
    known: &mut HashMap<u32, AssistantStreamItem>,
) {
    if let ResponseItem::Message {
        id,
        role: MessageRole::Assistant,
        phase,
        ..
    } = item
    {
        let stream = known.entry(index).or_insert_with(|| AssistantStreamItem {
            item_id: id.clone().or_else(|| Some(synthetic_msg_id(ns, index))),
            phase: *phase,
        });
        *id = stream.item_id.clone();
        if phase.is_some() {
            stream.phase = *phase;
        } else {
            *phase = stream.phase;
        }
    }
}

fn emitted_message(item: &ResponseItem, emitted: Option<(Option<MessagePhase>, String)>) -> bool {
    matches!(
        (item, emitted),
        (ResponseItem::Message { role: MessageRole::Assistant, content, phase, .. }, Some((p, t)))
            if *phase == p && output_text(content) == t
    )
}

fn emit_assistant_item(
    events: &EventSink,
    call_index: u32,
    item: &ResponseItem,
) -> Result<(), SvcErr> {
    if let ResponseItem::Message {
        id,
        role: MessageRole::Assistant,
        content,
        phase,
        ..
    } = item
    {
        emit_assistant_msg(
            events,
            call_index,
            id.as_deref(),
            *phase,
            output_text(content),
        )?;
    }
    Ok(())
}

pub(crate) async fn receive_compaction<S: ResponseEventSource>(
    source: &mut S,
    local: bool,
    transport: &'static str,
    observer: &ResponsesObserver,
    credentials: &Credentials,
    call_index: u32,
    started_at: Instant,
) -> Result<CompactionOutput, SvcErr> {
    let mut done_items = Vec::with_capacity(2);
    let mut timing = StreamTiming::new(started_at, None);
    let ctx = EventContext {
        transport,
        observer,
        credentials,
        phase: "compaction",
        call_index,
    };
    let responses = observer.wants_responses();

    loop {
        let (received, started_ns) = wait_next_text(source, &mut timing).await?;
        let event = decode_received(&received, started_ns, &mut timing, responses)?;
        match publish_received(&ctx, &received, event, &mut timing)
            .await?
            .0
        {
            Ev::ItemDone { item, .. } => done_items.push(item),
            Ev::Completed(resp) => {
                let done_items = completed_output(resp.output, done_items)?;
                let item = if local {
                    crate::client::session::compaction::summary_message(last_output_text(
                        &done_items,
                    ))
                } else {
                    let mut it = done_items
                        .into_iter()
                        .filter(|i| matches!(i, ResponseItem::Compaction { .. }));
                    match (it.next(), it.count()) {
                        (Some(item), 0) => item,
                        (first, rest) => {
                            return Err(SvcErr::invalid_compaction(
                                usize::from(first.is_some()) + rest,
                            ));
                        }
                    }
                };
                return Ok(CompactionOutput {
                    id: resp.id,
                    status: resp.status,
                    item,
                    usage: resp.usage,
                    time_to_first_event_ns: timing.first_event_ns.unwrap_or_default(),
                    time_to_first_output_ns: timing.first_output_ns,
                    pipeline_stats: timing.pipeline,
                    service_tier: resp
                        .service_tier
                        .as_deref()
                        .and_then(ServiceTier::from_reported),
                });
            }
            _ => {}
        }
    }
}

fn code_calls(items: &[ResponseItem]) -> Vec<CodeCall> {
    items
        .iter()
        .filter_map(|item| match item {
            ResponseItem::CustomToolCall {
                call_id,
                name,
                namespace,
                input,
                ..
            } => Some(CodeCall {
                call_id: call_id.to_string(),
                name: name.to_string(),
                namespace: call_namespace(namespace.as_deref()).map(str::to_owned),
                input: input.to_string(),
                kind: CodeCallKind::Custom,
            }),
            ResponseItem::FunctionCall {
                call_id,
                name,
                namespace,
                arguments,
                ..
            } => Some(CodeCall {
                call_id: call_id.to_string(),
                name: name.to_string(),
                namespace: call_namespace(namespace.as_deref()).map(str::to_owned),
                input: arguments.to_string(),
                kind: CodeCallKind::Function,
            }),
            ResponseItem::ToolSearchCall {
                call_id: Some(call_id),
                execution,
                arguments,
                ..
            } if execution.as_ref() == "client" => Some(CodeCall {
                call_id: call_id.to_string(),
                name: "tool_search".to_owned(),
                namespace: None,
                input: arguments.as_value().to_string(),
                kind: CodeCallKind::ToolSearch,
            }),
            _ => None,
        })
        .collect()
}

fn content_text(part: &ContentItem) -> Option<&str> {
    match part {
        ContentItem::OutputText { text, .. } | ContentItem::Refusal { refusal: text } => {
            Some(text.as_ref())
        }
        _ => None,
    }
}

fn last_output_text(items: &[ResponseItem]) -> &str {
    items
        .iter()
        .rev()
        .find_map(|item| match item {
            ResponseItem::Message {
                role: MessageRole::Assistant,
                content,
                ..
            } => content.iter().rev().find_map(content_text),
            _ => None,
        })
        .unwrap_or_default()
}

fn final_message(items: &[ResponseItem]) -> Option<String> {
    items.iter().rev().find_map(|item| match item {
        ResponseItem::Message {
            role: MessageRole::Assistant,
            content,
            phase,
            ..
        } if *phase != Some(MessagePhase::Commentary) => Some(output_text(content).into_owned()),
        _ => None,
    })
}

#[doc(hidden)]
pub fn final_message_for_sim(items: &[ResponseItem]) -> Option<String> {
    final_message(items)
}

#[doc(hidden)]
pub fn decode_incomplete_end_turn_for_sim(raw: &str) -> Result<Option<bool>, String> {
    match decode_wire_event(raw, false).map_err(|e| e.to_string())?.0 {
        Ev::Completed(c) => Ok(c.end_turn),
        _ => Ok(None),
    }
}

fn output_text(content: &[ContentItem]) -> Cow<'_, str> {
    let mut parts = content.iter().filter_map(content_text);
    let Some(first) = parts.next() else {
        return Cow::Borrowed("");
    };
    match parts.next() {
        None => Cow::Borrowed(first),
        Some(second) => {
            let mut text = String::from(first);
            text.push_str(second);
            text.extend(parts);
            Cow::Owned(text)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_content_item_deserializes_and_extracts() {
        let item: ContentItem =
            serde_json::from_str(r#"{"type":"refusal","refusal":"I cannot help with that."}"#)
                .expect("refusal content item deserializes");
        assert!(
            matches!(item, ContentItem::Refusal { ref refusal } if &**refusal == "I cannot help with that.")
        );
        assert_eq!(
            output_text(std::slice::from_ref(&item)),
            "I cannot help with that."
        );
        let items = vec![ResponseItem::Message {
            id: None,
            status: None,
            phase: Some(MessagePhase::FinalAnswer),
            role: MessageRole::Assistant,
            content: vec![item],
            internal_chat_message_metadata_passthrough: None,
        }];
        assert_eq!(last_output_text(&items), "I cannot help with that.");
        assert_eq!(
            final_message(&items).as_deref(),
            Some("I cannot help with that.")
        );
    }

    #[test]
    fn refusal_delta_and_done_decode_as_text_events() {
        let (delta_event, delta_resp) = decode_wire_event(
            r#"{"type":"response.refusal.delta","output_index":0,"delta":"Cannot comply"}"#,
            true,
        )
        .expect("refusal delta decodes");
        assert!(
            matches!(delta_event, Ev::TextDelta { output_index: Some(0), ref delta } if delta == "Cannot comply")
        );
        assert!(matches!(delta_resp, Some(Resp::OutputTextDelta(ref t)) if t == "Cannot comply"));
        let (done_event, done_resp) = decode_wire_event(
            r#"{"type":"response.refusal.done","output_index":0,"refusal":"Cannot comply."}"#,
            true,
        )
        .expect("refusal done decodes");
        assert!(done_resp.is_none());
        match done_event {
            Ev::TextDone {
                output_index: Some(0),
                text,
            } => {
                assert_eq!(
                    serde_json::from_str::<Text<'_>>(text.get())
                        .expect("valid string")
                        .0,
                    "Cannot comply."
                );
            }
            _ => panic!("expected TextDone for response.refusal.done"),
        }
    }
}
