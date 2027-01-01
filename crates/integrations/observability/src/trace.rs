use std::{
    cell::Cell,
    env,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel},
    },
    time::{Duration, Instant, SystemTime},
};

use crate::model::{
    Event, ExportError, Exported, KeyValue, SpanContext, SpanData, SpanKind, Status, Text,
};

const EVENT_ATTRIBUTES_MAX: usize = 128;
const SHUTDOWN_CHANNEL_FULL: &str = "Shutdown cannot be performed as Control channel is full. This can occur if user repeatedly calls force_flush/shutdown without finishing the previous call.";

pub trait SpanProcessor: Send + Sync {
    fn on_end(&self, span: SpanData);
    fn shutdown_with_timeout(&self, timeout: Duration) -> Exported;
}

pub trait SpanExporter: Send + 'static {
    fn export(&self, batch: Vec<SpanData>) -> Exported;
}

#[derive(Clone, Copy, Debug)]
enum Root {
    AlwaysOn,
    AlwaysOff,
    Ratio(f64),
}

#[derive(Clone, Copy, Debug)]
struct Sampler {
    parent_based: bool,
    root: Root,
}

impl Sampler {
    fn from_env() -> Self {
        let ratio = || {
            env::var("OTEL_TRACES_SAMPLER_ARG")
                .ok()
                .and_then(|r| r.parse::<f64>().ok())
                .unwrap_or(1.0)
        };
        let (parent_based, root) = match env::var("OTEL_TRACES_SAMPLER").as_deref() {
            Ok("always_on") => (false, Root::AlwaysOn),
            Ok("always_off") => (false, Root::AlwaysOff),
            Ok("traceidratio") => (false, Root::Ratio(ratio())),
            Ok("parentbased_always_off") => (true, Root::AlwaysOff),
            Ok("parentbased_traceidratio") => (true, Root::Ratio(ratio())),
            _ => (true, Root::AlwaysOn),
        };
        Self { parent_based, root }
    }

    fn samples(self, parent: &Parent, trace_id: u128) -> bool {
        match parent {
            Parent::Span(ctx) if self.parent_based => ctx.sampled,
            _ => match self.root {
                Root::AlwaysOn => true,
                Root::AlwaysOff => false,
                Root::Ratio(r) if r >= 1.0 => true,
                Root::Ratio(r) => {
                    ((trace_id as u64) >> 1) < (r.max(0.0) * ((1_u64 << 63) as f64)) as u64
                }
            },
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Limits {
    attributes: usize,
    events: usize,
    links: usize,
}

impl Limits {
    fn from_env() -> Self {
        let read = |name: &str| {
            env::var(name)
                .ok()
                .and_then(|v| u32::from_str(&v).ok())
                .unwrap_or(128) as usize
        };
        Self {
            attributes: read("OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT"),
            events: read("OTEL_SPAN_EVENT_COUNT_LIMIT"),
            links: read("OTEL_SPAN_LINK_COUNT_LIMIT"),
        }
    }
}

struct Provider {
    processors: Vec<Box<dyn SpanProcessor>>,
    sampler: Sampler,
    limits: Limits,
    shut_down: AtomicBool,
}

#[derive(Clone)]
pub struct Tracer(Arc<Provider>);

thread_local! {
    static SUPPRESSED: Cell<bool> = const { Cell::new(false) };
    static RANDOM: Cell<Option<[u64; 4]>> = const { Cell::new(None) };
}

pub(crate) fn suppress_on_this_thread() {
    SUPPRESSED.with(|s| s.set(true));
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Parent {
    Root,
    Suppressed,
    Span(SpanContext),
}

impl Parent {
    pub(crate) fn current() -> Self {
        if SUPPRESSED.with(Cell::get) {
            Self::Suppressed
        } else {
            Self::Root
        }
    }

    const fn span_id(&self) -> u64 {
        match self {
            Self::Span(ctx) => ctx.span_id,
            Self::Root | Self::Suppressed => 0,
        }
    }
}

fn next_random() -> u64 {
    RANDOM.with(|cell| {
        let mut s = cell.get().unwrap_or_else(|| {
            let mut seed = [0_u8; 32];
            nanocode_platform::fill_random(&mut seed).expect("os random");
            let words: [u64; 4] = std::array::from_fn(|i| {
                u64::from_le_bytes(seed[i * 8..i * 8 + 8].try_into().expect("8 bytes"))
            });
            assert!(words.iter().any(|&w| w != 0));
            words
        });
        let result = s[0].wrapping_add(s[3]).rotate_left(23).wrapping_add(s[0]);
        let shifted = s[1] << 17;
        s[2] ^= s[0];
        s[3] ^= s[1];
        s[1] ^= s[2];
        s[0] ^= s[3];
        s[2] ^= shifted;
        s[3] = s[3].rotate_left(45);
        cell.set(Some(s));
        result
    })
}

#[derive(Clone, Debug)]
pub(crate) struct Builder {
    pub(crate) name: Text,
    pub(crate) kind: Option<SpanKind>,
    pub(crate) start_time: SystemTime,
    pub(crate) attributes: Vec<KeyValue>,
    pub(crate) events: Vec<Event>,
    pub(crate) links: Vec<SpanContext>,
}

#[derive(Clone)]
pub(crate) struct Started {
    context: SpanContext,
    recording: Option<SpanData>,
    children: Parent,
    tracer: Tracer,
}

fn truncate<T>(items: &mut Vec<T>, limit: usize) -> u32 {
    let dropped = items.len().saturating_sub(limit);
    items.truncate(limit);
    u32::try_from(dropped).expect("dropped count")
}

fn push_capped<T>(items: &mut Vec<T>, dropped: &mut u32, limit: usize, item: T) {
    if items.len() < limit {
        items.push(item);
    } else {
        *dropped += 1;
    }
}

impl Tracer {
    #[must_use]
    pub fn new(processors: Vec<Box<dyn SpanProcessor>>) -> Self {
        Self(Arc::new(Provider {
            processors,
            sampler: Sampler::from_env(),
            limits: Limits::from_env(),
            shut_down: AtomicBool::new(false),
        }))
    }

    pub(crate) fn start(&self, mut b: Builder, parent: &Parent) -> Started {
        if matches!(parent, Parent::Suppressed) || self.0.shut_down.load(Ordering::Relaxed) {
            return Started {
                context: SpanContext::INVALID,
                recording: None,
                children: match parent {
                    Parent::Suppressed => Parent::Suppressed,
                    _ => Parent::Span(SpanContext::INVALID),
                },
                tracer: self.clone(),
            };
        }
        let span_id = next_random();
        let trace_id = match parent {
            Parent::Span(ctx) => ctx.trace_id,
            _ => u128::from(next_random()) | (u128::from(next_random()) << 64),
        };
        let sampled = self.0.sampler.samples(parent, trace_id);
        let context = SpanContext {
            trace_id,
            span_id,
            sampled,
        };
        let recording = sampled.then(|| {
            let limits = self.0.limits;
            let dropped_attributes_count = truncate(&mut b.attributes, limits.attributes);
            let dropped_links_count = truncate(&mut b.links, limits.links);
            let dropped_events_count = truncate(&mut b.events, limits.events);
            for ev in &mut b.events {
                ev.dropped_attributes_count = truncate(&mut ev.attributes, EVENT_ATTRIBUTES_MAX);
            }
            SpanData {
                context,
                parent_span_id: parent.span_id(),
                kind: b.kind.unwrap_or(SpanKind::Internal),
                name: b.name,
                start_time: b.start_time,
                end_time: b.start_time,
                attributes: b.attributes,
                dropped_attributes_count,
                events: b.events,
                dropped_events_count,
                links: b.links,
                dropped_links_count,
                status: Status::Unset,
            }
        });
        Started {
            context,
            recording,
            children: Parent::Span(context),
            tracer: self.clone(),
        }
    }

    pub fn shutdown_with_timeout(&self, timeout: Duration) -> Exported {
        if self
            .0
            .shut_down
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(ExportError::AlreadyShutdown);
        }
        let errors: Vec<_> = self
            .0
            .processors
            .iter()
            .filter_map(|p| p.shutdown_with_timeout(timeout).err())
            .collect();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(ExportError::InternalFailure(format!(
                "Shutdown errors: {errors:?}"
            )))
        }
    }
}

impl Started {
    pub(crate) const fn context(&self) -> SpanContext {
        self.context
    }

    pub(crate) const fn children(&self) -> Parent {
        self.children
    }

    pub(crate) fn set_status(&mut self, status: Status) {
        if let Some(rec) = &mut self.recording
            && status > rec.status
        {
            rec.status = status;
        }
    }

    pub(crate) fn set_attributes(&mut self, attrs: impl IntoIterator<Item = KeyValue>) {
        let limit = self.tracer.0.limits.attributes;
        if let Some(rec) = &mut self.recording {
            for attr in attrs {
                push_capped(
                    &mut rec.attributes,
                    &mut rec.dropped_attributes_count,
                    limit,
                    attr,
                );
            }
        }
    }

    pub(crate) fn add_event(&mut self, name: Text, mut attributes: Vec<KeyValue>) {
        let limit = self.tracer.0.limits.events;
        if let Some(rec) = &mut self.recording {
            let dropped = truncate(&mut attributes, EVENT_ATTRIBUTES_MAX);
            push_capped(
                &mut rec.events,
                &mut rec.dropped_events_count,
                limit,
                Event {
                    name,
                    timestamp: SystemTime::now(),
                    attributes,
                    dropped_attributes_count: dropped,
                },
            );
        }
    }

    pub(crate) fn add_link(&mut self, link: SpanContext) {
        let limit = self.tracer.0.limits.links;
        if let Some(rec) = &mut self.recording {
            push_capped(&mut rec.links, &mut rec.dropped_links_count, limit, link);
        }
    }

    pub(crate) fn end(self, timestamp: Option<SystemTime>) {
        let Some(mut data) = self.recording else {
            return;
        };
        let provider = &self.tracer.0;
        if provider.shut_down.load(Ordering::Relaxed) {
            return;
        }
        match timestamp {
            Some(ts) => data.end_time = ts,
            None if data.end_time == data.start_time => data.end_time = SystemTime::now(),
            None => {}
        }
        if let Some((last, others)) = provider.processors.split_last() {
            for p in others {
                p.on_end(data.clone());
            }
            last.on_end(data);
        }
    }
}

enum BatchMsg {
    Export,
    Shutdown(SyncSender<()>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatchConfig {
    pub max_queue_size: usize,
    pub scheduled_delay: Duration,
    pub max_export_batch_size: usize,
}

impl Default for BatchConfig {
    fn default() -> Self {
        Self {
            max_queue_size: 2_048,
            scheduled_delay: Duration::from_millis(5_000),
            max_export_batch_size: 512,
        }
    }
}

impl BatchConfig {
    #[must_use]
    pub fn with_env(self) -> Self {
        let read = |name: &str| env::var(name).ok().and_then(|v| usize::from_str(&v).ok());
        let max_queue_size = read("OTEL_BSP_MAX_QUEUE_SIZE").unwrap_or(self.max_queue_size);
        let scheduled_delay = env::var("OTEL_BSP_SCHEDULE_DELAY")
            .ok()
            .and_then(|d| u64::from_str(&d).ok())
            .map_or(self.scheduled_delay, Duration::from_millis);
        let max_export_batch_size = read("OTEL_BSP_MAX_EXPORT_BATCH_SIZE")
            .unwrap_or(self.max_export_batch_size)
            .min(max_queue_size);
        Self {
            max_queue_size,
            scheduled_delay,
            max_export_batch_size,
        }
    }
}

pub struct BatchSpanProcessor {
    spans: SyncSender<SpanData>,
    messages: SyncSender<BatchMsg>,
    export_requested: Arc<AtomicBool>,
    batch_size: Arc<AtomicUsize>,
    max_export_batch_size: usize,
}

struct Worker<E> {
    exporter: E,
    spans: Receiver<SpanData>,
    batch: Vec<SpanData>,
    batch_size: Arc<AtomicUsize>,
    export_requested: Arc<AtomicBool>,
    config: BatchConfig,
}

impl<E: SpanExporter> Worker<E> {
    fn run(mut self, messages: &Receiver<BatchMsg>) {
        suppress_on_this_thread();
        let mut last_export = Instant::now();
        loop {
            let remaining = self
                .config
                .scheduled_delay
                .checked_sub(last_export.elapsed())
                .unwrap_or(self.config.scheduled_delay);
            match messages.recv_timeout(remaining) {
                Ok(BatchMsg::Export) => {
                    self.export_requested.store(false, Ordering::Relaxed);
                    drop(self.export(&mut last_export));
                }
                Ok(BatchMsg::Shutdown(reply)) => {
                    drop(self.export(&mut last_export));
                    let _ = reply.send(());
                    return;
                }
                Err(RecvTimeoutError::Timeout) => drop(self.export(&mut last_export)),
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn export(&mut self, last_export: &mut Instant) -> Exported {
        let target = self.batch_size.load(Ordering::Acquire);
        let mut result = Ok(());
        let mut exported = 0;
        while target > 0 && exported < target {
            let limit = self.config.max_export_batch_size.min(target - exported);
            while let Ok(span) = self.spans.try_recv() {
                self.batch.push(span);
                if self.batch.len() == limit {
                    break;
                }
            }
            let count = self.batch.len();
            if count == 0 {
                break;
            }
            exported += count;
            *last_export = Instant::now();
            result = self.exporter.export(self.batch.split_off(0));
            self.batch_size.fetch_sub(count, Ordering::AcqRel);
        }
        result
    }
}

impl BatchSpanProcessor {
    pub fn new(exporter: impl SpanExporter, config: BatchConfig) -> Self {
        let (spans, rx_spans) = sync_channel(config.max_queue_size);
        let (messages, rx_msgs) = sync_channel(64);
        let batch_size = Arc::new(AtomicUsize::new(0));
        let export_requested = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            exporter,
            spans: rx_spans,
            batch: Vec::with_capacity(config.max_export_batch_size),
            batch_size: Arc::clone(&batch_size),
            export_requested: Arc::clone(&export_requested),
            config,
        };
        std::thread::Builder::new()
            .name("OpenTelemetry.Traces.BatchProcessor".to_owned())
            .spawn(move || worker.run(&rx_msgs))
            .expect("Failed to spawn thread");
        Self {
            spans,
            messages,
            export_requested,
            batch_size,
            max_export_batch_size: config.max_export_batch_size,
        }
    }
}

impl SpanProcessor for BatchSpanProcessor {
    fn on_end(&self, span: SpanData) {
        if self.spans.try_send(span).is_ok()
            && self.batch_size.fetch_add(1, Ordering::AcqRel) + 1 >= self.max_export_batch_size
            && !self.export_requested.load(Ordering::Relaxed)
            && !self.export_requested.swap(true, Ordering::Relaxed)
            && self.messages.try_send(BatchMsg::Export).is_err()
        {
            self.export_requested.store(false, Ordering::Relaxed);
        }
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> Exported {
        let (reply, resp) = sync_channel(1);
        match self.messages.try_send(BatchMsg::Shutdown(reply)) {
            Ok(()) => resp.recv_timeout(timeout).map_err(|e| match e {
                RecvTimeoutError::Timeout => ExportError::Timeout(timeout),
                RecvTimeoutError::Disconnected => ExportError::InternalFailure(e.to_string()),
            }),
            Err(TrySendError::Full(_)) => Err(ExportError::InternalFailure(
                SHUTDOWN_CHANNEL_FULL.to_owned(),
            )),
            Err(TrySendError::Disconnected(_)) => Err(ExportError::AlreadyShutdown),
        }
    }
}
