use std::{
    borrow::Cow,
    cell::Cell,
    env, fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant, SystemTime},
};

use nanocode_sync::{Atom, Map};
use nanocode_trace::{
    Event, Metadata,
    field::{Field, Visit},
    span::Attributes,
    subscriber::Interest,
};

use crate::{
    model::{ExportError, Exported, KeyValue, Resource, Scope, Text, Value},
    subscriber::{Context, Filter, Layer, SpanRef},
};

const I64_MAX: u64 = i64::MAX as u64;
const CARDINALITY_LIMIT: usize = 2_000;
const OVERFLOW_ATTRIBUTE: &str = "otel.metric.overflow";
pub(crate) const HISTOGRAM_BOUNDS: [f64; 15] = [
    0.0, 5.0, 10.0, 25.0, 50.0, 75.0, 100.0, 250.0, 500.0, 750.0, 1000.0, 2500.0, 5000.0, 7500.0,
    10000.0,
];
const HISTOGRAM_BUCKETS: usize = HISTOGRAM_BOUNDS.len() + 1;
const PREFIXES: [(&str, Kind); 4] = [
    ("gauge.", Kind::Gauge),
    ("monotonic_counter.", Kind::Counter),
    ("counter.", Kind::UpDownCounter),
    ("histogram.", Kind::Histogram),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Temporality {
    #[default]
    Cumulative,
    Delta,
    LowMemory,
}

impl std::str::FromStr for Temporality {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.to_lowercase().as_str() {
            "cumulative" => Ok(Self::Cumulative),
            "delta" => Ok(Self::Delta),
            "lowmemory" => Ok(Self::LowMemory),
            _ => Err(()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Counter,
    UpDownCounter,
    Histogram,
    Gauge,
}

impl Kind {
    const fn delta(self, pref: Temporality) -> bool {
        match pref {
            Temporality::Cumulative => false,
            Temporality::Delta => !matches!(self, Self::UpDownCounter),
            Temporality::LowMemory => matches!(self, Self::Counter | Self::Histogram),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Number {
    U64,
    I64,
    F64,
}

#[derive(Clone, Copy, Debug)]
enum Measurement {
    U64(u64),
    I64(i64),
    F64(f64),
}

impl Measurement {
    const fn number(self) -> Number {
        match self {
            Self::U64(_) => Number::U64,
            Self::I64(_) => Number::I64,
            Self::F64(_) => Number::F64,
        }
    }

    const fn zero(n: Number) -> Self {
        match n {
            Number::U64 => Self::U64(0),
            Number::I64 => Self::I64(0),
            Number::F64 => Self::F64(0.0),
        }
    }

    const fn bounds(n: Number) -> (Self, Self) {
        match n {
            Number::U64 => (Self::U64(u64::MAX), Self::U64(u64::MIN)),
            Number::I64 => (Self::I64(i64::MAX), Self::I64(i64::MIN)),
            Number::F64 => (Self::F64(f64::MAX), Self::F64(f64::MIN)),
        }
    }

    fn add(self, other: Self) -> Self {
        match (self, other) {
            (Self::U64(a), Self::U64(b)) => Self::U64(a.wrapping_add(b)),
            (Self::I64(a), Self::I64(b)) => Self::I64(a.wrapping_add(b)),
            (Self::F64(a), Self::F64(b)) => Self::F64(a + b),
            _ => unreachable!(),
        }
    }

    fn less(self, other: Self) -> bool {
        match (self, other) {
            (Self::U64(a), Self::U64(b)) => a < b,
            (Self::I64(a), Self::I64(b)) => a < b,
            (Self::F64(a), Self::F64(b)) => a < b,
            _ => unreachable!(),
        }
    }

    const fn float(self) -> f64 {
        match self {
            Self::U64(v) => v as f64,
            Self::I64(v) => v as f64,
            Self::F64(v) => v,
        }
    }

    fn point(self) -> Point {
        match self {
            Self::U64(v) => Point::Int(i64::try_from(v).unwrap_or_default()),
            Self::I64(v) => Point::Int(v),
            Self::F64(v) => Point::Double(v),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Point {
    Int(i64),
    Double(f64),
}

#[derive(Clone, Debug)]
struct Buckets {
    counts: [u64; HISTOGRAM_BUCKETS],
    count: u64,
    total: Measurement,
    min: Measurement,
    max: Measurement,
}

#[derive(Clone, Debug)]
enum Aggregate {
    Sum(Measurement),
    Gauge(Measurement),
    Histogram(Buckets),
}

impl Aggregate {
    const fn new(kind: Kind, n: Number) -> Self {
        match kind {
            Kind::Counter | Kind::UpDownCounter => Self::Sum(Measurement::zero(n)),
            Kind::Gauge => Self::Gauge(Measurement::zero(n)),
            Kind::Histogram => {
                let (min, max) = Measurement::bounds(n);
                Self::Histogram(Buckets {
                    counts: [0; HISTOGRAM_BUCKETS],
                    count: 0,
                    total: Measurement::zero(n),
                    min,
                    max,
                })
            }
        }
    }

    fn update(&mut self, value: Measurement) {
        match self {
            Self::Sum(total) => *total = total.add(value),
            Self::Gauge(last) => *last = value,
            Self::Histogram(b) => {
                let f = value.float();
                b.total = b.total.add(value);
                b.count += 1;
                b.counts[HISTOGRAM_BOUNDS.partition_point(|bound| *bound < f)] += 1;
                if value.less(b.min) {
                    b.min = value;
                }
                if b.max.less(value) {
                    b.max = value;
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
struct Tracker {
    attributes: Vec<KeyValue>,
    aggregate: Aggregate,
    updated: bool,
    sequence: u64,
}

#[derive(Clone, Debug)]
struct Values {
    trackers: Map<Vec<KeyValue>, Tracker>,
    count: usize,
    sequence: u64,
    started: SystemTime,
}

fn sorted(attributes: &[KeyValue]) -> Vec<KeyValue> {
    let mut s = attributes.to_vec();
    s.sort_by(|a, b| a.key.cmp(&b.key));
    s.dedup_by(|a, b| a.key == b.key);
    s
}

fn overflow() -> Vec<KeyValue> {
    vec![KeyValue::new(OVERFLOW_ATTRIBUTE, true)]
}

impl Values {
    fn new() -> Self {
        Self {
            trackers: Map::new(),
            count: 0,
            sequence: 0,
            started: SystemTime::now(),
        }
    }

    fn measure(&mut self, fresh: &Aggregate, value: Measurement, attributes: &[KeyValue]) {
        let is_empty = attributes.is_empty();
        let key = if is_empty {
            Vec::new()
        } else {
            let k = sorted(attributes);
            if self.trackers.contains_key(&k) || self.count < CARDINALITY_LIMIT {
                k
            } else {
                overflow()
            }
        };
        if let Some(t) = self.trackers.get_mut(&key) {
            t.aggregate.update(value);
            t.updated = true;
            return;
        }
        let counted = !is_empty && (key != overflow() || self.count < CARDINALITY_LIMIT);
        let sequence = if is_empty {
            0
        } else {
            self.sequence += 1;
            self.sequence
        };
        let mut tracker = Tracker {
            attributes: if is_empty {
                Vec::new()
            } else if counted {
                attributes.to_vec()
            } else {
                overflow()
            },
            aggregate: fresh.clone(),
            updated: true,
            sequence,
        };
        tracker.aggregate.update(value);
        self.trackers.insert(key, tracker);
        if counted {
            self.count += 1;
        }
    }

    fn collect(
        &mut self,
        delta: bool,
        fresh: &Aggregate,
    ) -> (SystemTime, SystemTime, Vec<Tracker>) {
        let now = SystemTime::now();
        let start = self.started;
        if delta {
            self.started = now;
        }
        let mut trackers: Vec<_> = self.trackers.iter().collect();
        trackers.sort_by_key(|(_, t)| t.sequence);
        let mut points = Vec::new();
        let mut stale = Vec::new();
        for (key, t) in trackers {
            if !delta || t.updated {
                points.push(t.clone());
            } else if !key.is_empty() && *key != overflow() {
                stale.push(key.clone());
            }
        }
        if delta {
            for key in &stale {
                self.trackers.remove(key);
            }
            self.count -= stale.len();
            for (_, t) in self.trackers.iter_mut() {
                if t.updated {
                    t.updated = false;
                    t.aggregate = fresh.clone();
                }
            }
        }
        (start, now, points)
    }
}

struct Stream {
    name: Text,
    kind: Kind,
    delta: bool,
    fresh: Aggregate,
    values: Atom<Values>,
}

impl Stream {
    fn measure(&self, value: Measurement, attributes: &[KeyValue]) {
        self.values
            .update(|v| v.measure(&self.fresh, value, attributes));
    }

    fn collect(&self) -> Option<Metric> {
        let (start, time, trackers) = self.values.update(|v| v.collect(self.delta, &self.fresh));
        if trackers.is_empty() {
            return None;
        }
        let num = |t: Tracker| match t.aggregate {
            Aggregate::Sum(v) | Aggregate::Gauge(v) => NumberPoint {
                attributes: t.attributes,
                value: v.point(),
            },
            Aggregate::Histogram(_) => unreachable!(),
        };
        let data = match self.kind {
            Kind::Counter | Kind::UpDownCounter => MetricData::Sum {
                points: trackers.into_iter().map(num).collect(),
                start,
                time,
                delta: self.delta,
                monotonic: self.kind == Kind::Counter,
            },
            Kind::Gauge => MetricData::Gauge {
                points: trackers.into_iter().map(num).collect(),
                start,
                time,
            },
            Kind::Histogram => MetricData::Histogram {
                points: trackers
                    .into_iter()
                    .map(|t| match t.aggregate {
                        Aggregate::Histogram(b) => HistogramPoint {
                            attributes: t.attributes,
                            count: b.count,
                            sum: b.total.float(),
                            bucket_counts: b.counts,
                            min: b.min.float(),
                            max: b.max.float(),
                        },
                        _ => unreachable!(),
                    })
                    .collect(),
                start,
                time,
                delta: self.delta,
            },
        };
        Some(Metric {
            name: self.name.clone(),
            data,
        })
    }
}

pub(crate) struct NumberPoint {
    pub(crate) attributes: Vec<KeyValue>,
    pub(crate) value: Point,
}

pub(crate) struct HistogramPoint {
    pub(crate) attributes: Vec<KeyValue>,
    pub(crate) count: u64,
    pub(crate) sum: f64,
    pub(crate) bucket_counts: [u64; HISTOGRAM_BUCKETS],
    pub(crate) min: f64,
    pub(crate) max: f64,
}

pub(crate) enum MetricData {
    Sum {
        points: Vec<NumberPoint>,
        start: SystemTime,
        time: SystemTime,
        delta: bool,
        monotonic: bool,
    },
    Gauge {
        points: Vec<NumberPoint>,
        start: SystemTime,
        time: SystemTime,
    },
    Histogram {
        points: Vec<HistogramPoint>,
        start: SystemTime,
        time: SystemTime,
        delta: bool,
    },
}

pub(crate) struct Metric {
    pub(crate) name: Text,
    pub(crate) data: MetricData,
}

pub(crate) struct ResourceMetrics<'a> {
    pub(crate) resource: &'a Resource,
    pub(crate) scope: &'a Scope,
    pub(crate) metrics: Vec<Metric>,
}

pub(crate) trait MetricExporter: Send + Sync + 'static {
    fn export(&self, metrics: &ResourceMetrics<'_>) -> Exported;
    fn shutdown(&self) -> Exported;
    fn temporality(&self) -> Temporality;
}

#[derive(Clone, Default)]
struct Streams {
    by_id: Map<(String, Kind, Number), Arc<Stream>>,
    order: Vec<Arc<Stream>>,
}

struct Collector {
    streams: Atom<Streams>,
    exporter: Box<dyn MetricExporter>,
    resource: Resource,
    scope: Scope,
}

impl Collector {
    fn stream(&self, name: &'static str, kind: Kind, number: Number) -> Arc<Stream> {
        let id = (name.to_lowercase(), kind, number);
        let delta = kind.delta(self.exporter.temporality());
        self.streams.update(|s| {
            if let Some(stream) = s.by_id.get(&id) {
                return Arc::clone(stream);
            }
            let stream = Arc::new(Stream {
                name: Cow::Borrowed(name),
                kind,
                delta,
                values: Atom::new(Values::new()),
                fresh: Aggregate::new(kind, number),
            });
            s.by_id.insert(id.clone(), Arc::clone(&stream));
            s.order.push(Arc::clone(&stream));
            stream
        })
    }

    fn collect_and_export(&self) -> Exported {
        let metrics: Vec<_> = self
            .streams
            .get()
            .order
            .iter()
            .filter_map(|s| s.collect())
            .collect();
        if metrics.is_empty() {
            return Ok(());
        }
        self.exporter.export(&ResourceMetrics {
            resource: &self.resource,
            scope: &self.scope,
            metrics,
        })
    }

    fn run(&self, rx: &Receiver<Sender<bool>>, interval: Duration) {
        super::trace::suppress_on_this_thread();
        let mut remaining = interval;
        loop {
            match rx.recv_timeout(remaining) {
                Ok(reply) => {
                    let ok = self.collect_and_export().is_ok() && self.exporter.shutdown().is_ok();
                    let _ = reply.send(ok);
                    return;
                }
                Err(RecvTimeoutError::Timeout) => {
                    let started = Instant::now();
                    drop(self.collect_and_export());
                    remaining = interval
                        .checked_sub(started.elapsed())
                        .unwrap_or(Duration::ZERO);
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

pub(crate) struct Meter {
    pipelines: Vec<(Arc<Collector>, Sender<Sender<bool>>)>,
    shut_down: AtomicBool,
}

impl Meter {
    pub(crate) const fn new() -> Self {
        Self {
            pipelines: Vec::new(),
            shut_down: AtomicBool::new(false),
        }
    }

    pub(crate) fn add(
        &mut self,
        exporter: Box<dyn MetricExporter>,
        resource: &Resource,
        scope: &Scope,
        threads: &mut Vec<crate::Start>,
    ) {
        let collector = Arc::new(Collector {
            streams: Atom::default(),
            exporter,
            resource: resource.clone(),
            scope: scope.clone(),
        });
        let (tx, rx) = mpsc::channel();
        let interval = env::var("OTEL_METRIC_EXPORT_INTERVAL")
            .ok()
            .and_then(|v| v.parse().map(Duration::from_millis).ok())
            .unwrap_or(Duration::from_secs(60));
        let running = Arc::clone(&collector);
        threads.push(Box::new(move || {
            drop(
                std::thread::Builder::new()
                    .name("OpenTelemetry.Metrics.PeriodicReader".to_owned())
                    .spawn(move || running.run(&rx, interval)),
            );
        }));
        self.pipelines.push((collector, tx));
    }

    pub(crate) fn shutdown(&self) -> Exported {
        if self.shut_down.swap(true, Ordering::SeqCst) {
            return Err(ExportError::AlreadyShutdown);
        }
        let wait = Duration::from_secs(5);
        let errors: Vec<_> = self
            .pipelines
            .iter()
            .filter_map(|(_, tx)| {
                let (reply, resp) = mpsc::channel();
                tx.send(reply)
                    .map_err(|e| ExportError::InternalFailure(e.to_string()))
                    .and_then(|()| match resp.recv_timeout(wait) {
                        Ok(true) => Ok(()),
                        Ok(false) | Err(RecvTimeoutError::Disconnected) => Err(
                            ExportError::InternalFailure("Failed to shutdown".to_owned()),
                        ),
                        Err(RecvTimeoutError::Timeout) => Err(ExportError::Timeout(wait)),
                    })
                    .err()
            })
            .collect();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(ExportError::InternalFailure(format!("{errors:?}")))
        }
    }

    fn instrument(&self, name: &'static str, kind: Kind, n: Number) -> Option<Vec<Arc<Stream>>> {
        let valid = !name.is_empty()
            && name.len() <= 255
            && name.starts_with(|c: char| c.is_ascii_alphabetic())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '/'));
        valid.then(|| {
            self.pipelines
                .iter()
                .map(|(c, _)| c.stream(name, kind, n))
                .collect()
        })
    }
}

type Instruments = Map<(&'static str, Kind, Number), Arc<[Arc<Stream>]>>;
type Measured = Vec<(&'static str, Kind, Measurement)>;

thread_local! {
    static BUFFERS: Cell<(Vec<KeyValue>, Measured)> = const { Cell::new((Vec::new(), Vec::new())) };
}

pub(crate) struct MetricsLayer {
    meter: Arc<Meter>,
    instruments: Atom<Instruments>,
}

impl MetricsLayer {
    pub(crate) fn new(meter: Arc<Meter>) -> Self {
        Self {
            meter,
            instruments: Atom::default(),
        }
    }

    fn measure(&self, name: &'static str, kind: Kind, value: Measurement, attrs: &[KeyValue]) {
        let key = (name, kind, value.number());
        let streams = self
            .instruments
            .read(|m| m.get(&key).cloned())
            .unwrap_or_else(|| {
                self.instruments.update(|m| {
                    m.entry(key)
                        .or_insert_with(|| {
                            self.meter
                                .instrument(name, kind, value.number())
                                .map_or_else(|| Arc::from([]), Arc::from)
                        })
                        .clone()
                })
            });
        for stream in streams.iter() {
            stream.measure(value, attrs);
        }
    }
}

fn strip_metric(name: &'static str) -> Option<(&'static str, Kind)> {
    PREFIXES
        .into_iter()
        .find_map(|(prefix, kind)| name.strip_prefix(prefix).map(|m| (m, kind)))
}

struct Visited {
    attributes: Vec<KeyValue>,
    metrics: Measured,
}

impl Visit for Visited {
    fn record_debug(&mut self, f: &Field, v: &dyn fmt::Debug) {
        self.attributes
            .push(KeyValue::new(f.name(), format!("{v:?}")));
    }

    fn record_u64(&mut self, f: &Field, v: u64) {
        match strip_metric(f.name()) {
            Some((m, Kind::UpDownCounter)) if v <= I64_MAX => {
                self.metrics
                    .push((m, Kind::UpDownCounter, Measurement::I64(v as i64)));
            }
            Some((_, Kind::UpDownCounter)) => {
                eprintln!(
                    "[tracing-opentelemetry]: Received Counter metric, but provided u64: {v} is greater than i64::MAX. Ignoring this metric."
                );
            }
            Some((m, kind)) => self.metrics.push((m, kind, Measurement::U64(v))),
            None if v <= I64_MAX => self
                .attributes
                .push(KeyValue::new(f.name(), Value::I64(v as i64))),
            None => {}
        }
    }

    fn record_f64(&mut self, f: &Field, v: f64) {
        match strip_metric(f.name()) {
            Some((m, kind)) => self.metrics.push((m, kind, Measurement::F64(v))),
            None => self.attributes.push(KeyValue::new(f.name(), v)),
        }
    }

    fn record_i64(&mut self, f: &Field, v: i64) {
        match strip_metric(f.name()) {
            Some((m, Kind::Counter)) => {
                self.metrics
                    .push((m, Kind::Counter, Measurement::U64(v as u64)))
            }
            Some((m, kind @ (Kind::Gauge | Kind::UpDownCounter))) => {
                self.metrics.push((m, kind, Measurement::I64(v)));
            }
            _ => self.attributes.push(KeyValue::new(f.name(), v)),
        }
    }

    fn record_str(&mut self, f: &Field, v: &str) {
        self.attributes.push(KeyValue::new(f.name(), v.to_owned()));
    }

    fn record_bool(&mut self, f: &Field, v: bool) {
        self.attributes.push(KeyValue::new(f.name(), v));
    }
}

impl Layer for MetricsLayer {
    type Span = ();

    fn new_span(&self, _: &Attributes<'_>, _: &SpanRef<'_, ()>, _: &Context<'_, ()>) {}

    fn on_event(&self, event: &Event<'_>, _: &Context<'_, ()>) {
        let (attributes, metrics) = BUFFERS.take();
        let mut visited = Visited {
            attributes,
            metrics,
        };
        event.record(&mut visited);
        for (name, kind, value) in visited.metrics.drain(..) {
            self.measure(name, kind, value, &visited.attributes);
        }
        visited.attributes.clear();
        BUFFERS.set((visited.attributes, visited.metrics));
    }
}

pub(crate) struct MetricsFilter;

fn metrics_event(meta: &Metadata<'_>) -> bool {
    meta.is_event()
        && meta
            .fields()
            .iter()
            .any(|f| strip_metric(f.name()).is_some())
}

impl Filter for MetricsFilter {
    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        metrics_event(meta)
    }

    fn callsite_enabled(&self, meta: &'static Metadata<'static>) -> Interest {
        if metrics_event(meta) {
            Interest::always()
        } else {
            Interest::never()
        }
    }
}
