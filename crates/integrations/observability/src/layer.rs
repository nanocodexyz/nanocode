use std::{
    borrow::Cow,
    fmt, mem,
    time::{Instant, SystemTime},
};

use nanocode_sync::Atom;
use nanocode_trace::{
    Event,
    field::{Field, Visit},
    span::{Attributes, Record},
};

use crate::{
    model::{Event as SpanEvent, KeyValue, SpanContext, SpanKind, Status, Text, Value},
    subscriber::{Context, Layer, Registry, SpanRef},
    trace::{Builder, Parent, Started, Tracer},
};

const FIELD_EXCEPTION_MESSAGE: &str = "exception.message";
const FIELD_EXCEPTION_STACKTRACE: &str = "exception.stacktrace";

thread_local! {
    static THREAD_ID: i64 = {
        let debug = format!("{:?}", std::thread::current().id());
        debug
            .strip_prefix("ThreadId(")
            .and_then(|s| s.strip_suffix(')'))
            .expect("ThreadId(N)")
            .parse::<u64>()
            .expect("thread id") as i64
    };
}

pub struct OtelLayer {
    tracer: Tracer,
}

#[derive(Clone)]
enum State {
    Building {
        builder: Builder,
        parent: Parent,
        status: Status,
    },
    Started(Started),
}

#[derive(Clone)]
struct OtelData {
    state: State,
    end_time: Option<SystemTime>,
    tracer: Tracer,
}

#[derive(Clone, Copy)]
struct Timings {
    idle: i64,
    busy: i64,
    last: Instant,
    entered: u64,
}

#[derive(Clone)]
struct OtelSlot {
    data: Option<OtelData>,
    timings: Option<Timings>,
}

pub struct OtelSpan(Atom<OtelSlot>);

fn nanos(from: Instant, to: Instant) -> i64 {
    i64::try_from(to.duration_since(from).as_nanos()).expect("span nanos")
}

fn span_kind(text: &str) -> Option<SpanKind> {
    [
        ("server", SpanKind::Server),
        ("client", SpanKind::Client),
        ("producer", SpanKind::Producer),
        ("consumer", SpanKind::Consumer),
        ("internal", SpanKind::Internal),
    ]
    .into_iter()
    .find_map(|(name, kind)| text.eq_ignore_ascii_case(name).then_some(kind))
}

const fn status(text: &str) -> Status {
    if text.eq_ignore_ascii_case("ok") {
        Status::Ok
    } else if text.eq_ignore_ascii_case("error") {
        Status::Error(Cow::Borrowed(""))
    } else {
        Status::Unset
    }
}

#[derive(Clone, Default)]
struct Updates {
    name: Option<Text>,
    kind: Option<SpanKind>,
    status: Option<Status>,
    attributes: Vec<KeyValue>,
}

impl Updates {
    fn apply(&self, builder: &mut Builder, held: &mut Status) {
        if let Some(name) = &self.name {
            builder.name = name.clone();
        }
        if let Some(kind) = self.kind {
            builder.kind = Some(kind);
        }
        if let Some(status) = &self.status {
            *held = status.clone();
        }
        builder.attributes.extend(self.attributes.iter().cloned());
    }

    fn apply_started(&self, span: &mut Started) {
        if let Some(status) = &self.status {
            span.set_status(status.clone());
        }
        if !self.attributes.is_empty() {
            span.set_attributes(self.attributes.iter().cloned());
        }
    }
}

fn exception_attrs(
    field: &Field,
    value: &(dyn std::error::Error + 'static),
) -> ([KeyValue; 2], [KeyValue; 2]) {
    let mut chain = Vec::new();
    let mut next = value.source();
    while let Some(source) = next {
        chain.push(Cow::Owned(source.to_string()));
        next = source.source();
    }
    let msg = value.to_string();
    (
        [
            KeyValue::new(FIELD_EXCEPTION_MESSAGE, msg.clone()),
            KeyValue::new(FIELD_EXCEPTION_STACKTRACE, Value::Strings(chain.clone())),
        ],
        [
            KeyValue::new(field.name(), msg),
            KeyValue::new(format!("{}.chain", field.name()), Value::Strings(chain)),
        ],
    )
}

struct SpanAttributes<'a>(&'a mut Updates);

impl SpanAttributes<'_> {
    fn record_text(&mut self, name: &'static str, text: String) {
        match name {
            "otel.name" => self.0.name = Some(Cow::Owned(text)),
            "otel.kind" => self.0.kind = span_kind(&text),
            "otel.status_code" => self.0.status = Some(status(&text)),
            "otel.status_description" => self.0.status = Some(Status::Error(Cow::Owned(text))),
            name => self.0.attributes.push(KeyValue::new(name, text)),
        }
    }
}

impl Visit for SpanAttributes<'_> {
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.attributes.push(KeyValue::new(field.name(), value));
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.0.attributes.push(KeyValue::new(field.name(), value));
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0.attributes.push(KeyValue::new(field.name(), value));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.record_text(field.name(), value.to_owned());
    }
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.record_text(field.name(), format!("{value:?}"));
    }
    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        let (exc, attrs) = exception_attrs(field, value);
        self.0.attributes.extend(exc.into_iter().chain(attrs));
    }
}

struct EventFields<'a> {
    name: &'a mut Text,
    attributes: &'a mut Vec<KeyValue>,
    updates: &'a mut Option<Updates>,
}

impl EventFields<'_> {
    fn record_val<T: fmt::Display + Into<Value>>(&mut self, field: &Field, value: T) {
        match field.name() {
            "message" => *self.name = Cow::Owned(value.to_string()),
            name => self.attributes.push(KeyValue::new(name, value)),
        }
    }

    fn error(&mut self, text: String) {
        self.updates.get_or_insert_with(Updates::default).status =
            Some(Status::Error(Cow::Owned(text.clone())));
        *self.name = Cow::Borrowed("exception");
        self.attributes
            .push(KeyValue::new(FIELD_EXCEPTION_MESSAGE, text));
    }
}

impl Visit for EventFields<'_> {
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.record_val(field, value);
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.record_val(field, value);
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.record_val(field, value);
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => *self.name = Cow::Owned(value.to_owned()),
            "error" if self.name.is_empty() => self.error(format!("{value:?}")),
            name => self.attributes.push(KeyValue::new(name, value.to_owned())),
        }
    }
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let text = format!("{value:?}");
        match field.name() {
            "message" => *self.name = Cow::Owned(text),
            "error" if self.name.is_empty() => self.error(text),
            name => self.attributes.push(KeyValue::new(name, text)),
        }
    }
    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        let (exc, attrs) = exception_attrs(field, value);
        self.updates
            .get_or_insert_with(Updates::default)
            .attributes
            .extend(exc.clone());
        self.attributes.extend(exc.into_iter().chain(attrs));
    }
}

impl OtelData {
    fn start(&mut self) -> &mut Started {
        if let State::Building {
            builder,
            parent,
            status,
        } = &mut self.state
        {
            let taken = Builder {
                name: mem::take(&mut builder.name),
                kind: builder.kind,
                start_time: builder.start_time,
                attributes: mem::take(&mut builder.attributes),
                events: mem::take(&mut builder.events),
                links: mem::take(&mut builder.links),
            };
            let mut started = self.tracer.start(taken, parent);
            started.set_status(mem::take(status));
            self.state = State::Started(started);
        }
        match &mut self.state {
            State::Started(started) => started,
            State::Building { .. } => unreachable!(),
        }
    }
}

impl OtelSpan {
    fn started(&self) -> Option<(SpanContext, Parent)> {
        self.0.update(|slot| {
            let started = slot.data.as_mut()?.start();
            Some((started.context(), started.children()))
        })
    }
}

impl OtelLayer {
    #[must_use]
    pub const fn new(tracer: Tracer) -> Self {
        Self { tracer }
    }

    fn started(span: &SpanRef<'_, OtelSpan>) -> Option<(SpanContext, Parent)> {
        span.data()?.started()
    }

    fn parent(&self, attrs: &Attributes<'_>, ctx: &Context<'_, OtelSpan>) -> Parent {
        if let Some((_, parent)) = attrs
            .parent()
            .and_then(|p| ctx.span(p))
            .and_then(|s| Self::started(&s))
        {
            return parent;
        }
        if !attrs.is_contextual() {
            return Parent::Root;
        }
        ctx.lookup_current()
            .and_then(|s| Self::started(&s))
            .map_or_else(Parent::current, |(_, parent)| parent)
    }
}

fn location(meta: &nanocode_trace::Metadata<'_>, attrs: &mut Vec<KeyValue>) {
    if let Some(file) = meta.file() {
        attrs.push(KeyValue::new("code.file.path", file.to_owned()));
    }
    if let Some(module) = meta.module_path() {
        attrs.push(KeyValue::new("code.module.name", module.to_owned()));
    }
    if let Some(line) = meta.line() {
        attrs.push(KeyValue::new("code.line.number", i64::from(line)));
    }
}

impl Layer for OtelLayer {
    type Span = OtelSpan;

    fn new_span(
        &self,
        attrs: &Attributes<'_>,
        _span: &SpanRef<'_, OtelSpan>,
        ctx: &Context<'_, OtelSpan>,
    ) -> OtelSpan {
        let parent = self.parent(attrs, ctx);
        let meta = attrs.metadata();
        let mut builder = Builder {
            name: Cow::Borrowed(meta.name()),
            kind: None,
            start_time: SystemTime::now(),
            attributes: Vec::new(),
            events: Vec::new(),
            links: Vec::new(),
        };
        location(meta, &mut builder.attributes);
        THREAD_ID.with(|id| builder.attributes.push(KeyValue::new("thread.id", *id)));
        if let Some(name) = std::thread::current().name() {
            builder
                .attributes
                .push(KeyValue::new("thread.name", name.to_owned()));
        }
        builder
            .attributes
            .push(KeyValue::new("target", meta.target().to_owned()));
        let mut updates = Updates::default();
        attrs.record(&mut SpanAttributes(&mut updates));
        let mut status = Status::Unset;
        updates.apply(&mut builder, &mut status);
        OtelSpan(Atom::new(OtelSlot {
            data: Some(OtelData {
                state: State::Building {
                    builder,
                    parent,
                    status,
                },
                end_time: None,
                tracer: self.tracer.clone(),
            }),
            timings: Some(Timings {
                idle: 0,
                busy: 0,
                last: Instant::now(),
                entered: 0,
            }),
        }))
    }

    fn on_enter(&self, span: &SpanRef<'_, OtelSpan>, _: &Context<'_, OtelSpan>) {
        let now = Instant::now();
        span.data().expect("span data").0.update(|slot| {
            if let Some(t) = &mut slot.timings {
                if t.entered == 0 {
                    t.idle += nanos(t.last, now);
                    t.last = now;
                }
                t.entered += 1;
            }
        });
    }

    fn on_exit(&self, span: &SpanRef<'_, OtelSpan>, _: &Context<'_, OtelSpan>) {
        let at = Instant::now();
        let ended = SystemTime::now();
        span.data().expect("span data").0.update(|slot| {
            if let Some(data) = &mut slot.data {
                data.end_time = Some(ended);
            }
            if let Some(t) = &mut slot.timings {
                t.entered -= 1;
                if t.entered == 0 {
                    t.busy += nanos(t.last, at);
                    t.last = at;
                }
            }
        });
    }

    fn on_record(
        &self,
        span: &SpanRef<'_, OtelSpan>,
        values: &Record<'_>,
        _: &Context<'_, OtelSpan>,
    ) {
        let mut updates = Updates::default();
        values.record(&mut SpanAttributes(&mut updates));
        span.data().expect("span data").0.update(|slot| {
            if let Some(data) = &mut slot.data {
                match &mut data.state {
                    State::Building {
                        builder, status, ..
                    } => updates.apply(builder, status),
                    State::Started(started) => updates.apply_started(started),
                }
            }
        });
    }

    fn on_follows_from(
        &self,
        span: &SpanRef<'_, OtelSpan>,
        follows: &SpanRef<'_, OtelSpan>,
        _: &Context<'_, OtelSpan>,
    ) {
        let Some((link, _)) = Self::started(follows) else {
            return;
        };
        span.data().expect("span data").0.update(|slot| {
            if let Some(data) = &mut slot.data {
                match &mut data.state {
                    State::Building { builder, .. } => builder.links.push(link),
                    State::Started(started) => started.add_link(link),
                }
            }
        });
    }

    fn on_event(&self, event: &Event<'_>, ctx: &Context<'_, OtelSpan>) {
        let Some(span) = ctx.event_span(event) else {
            return;
        };
        let meta = event.metadata();
        let timestamp = SystemTime::now();
        let mut name = Cow::Borrowed("");
        let mut attributes = vec![
            KeyValue::new("level", meta.level().as_str()),
            KeyValue::new("target", meta.target()),
        ];
        let mut updates = None;
        event.record(&mut EventFields {
            name: &mut name,
            attributes: &mut attributes,
            updates: &mut updates,
        });
        if name.is_empty() {
            name = Cow::Borrowed(meta.name());
        }
        location(meta, &mut attributes);
        let error = *meta.level() == nanocode_trace::Level::ERROR;
        span.data().expect("span data").0.update(|slot| {
            let Some(data) = &mut slot.data else { return };
            match &mut data.state {
                State::Building {
                    builder, status, ..
                } => {
                    if *status == Status::Unset && error {
                        *status = Status::Error(Cow::Borrowed(""));
                    }
                    if let Some(u) = &updates {
                        u.apply(builder, status);
                    }
                    builder.events.push(SpanEvent {
                        name: name.clone(),
                        timestamp,
                        attributes: attributes.clone(),
                        dropped_attributes_count: 0,
                    });
                }
                State::Started(started) => {
                    if error {
                        started.set_status(Status::Error(Cow::Borrowed("")));
                    }
                    if let Some(u) = &updates {
                        u.apply_started(started);
                    }
                    started.add_event(name.clone(), attributes.clone());
                }
            }
        });
    }

    fn on_close(&self, span: &SpanRef<'_, OtelSpan>, _: &Context<'_, OtelSpan>) {
        let (Some(data), timings) = span
            .data()
            .expect("span data")
            .0
            .update(|slot| (slot.data.take(), slot.timings.take()))
        else {
            return;
        };
        let mut started = match data.state {
            State::Building {
                builder,
                parent,
                status,
            } => {
                let mut started = self.tracer.start(builder, &parent);
                started.set_status(status);
                started
            }
            State::Started(started) => started,
        };
        if let Some(t) = timings {
            started.set_attributes([
                KeyValue::new("busy_ns", t.busy),
                KeyValue::new("idle_ns", t.idle),
            ]);
        }
        started.end(data.end_time);
    }
}

fn with_otel<R>(span: &nanocode_trace::Span, f: impl FnOnce(&OtelSpan) -> R) -> Option<R> {
    span.with_subscriber(|(id, dispatch)| {
        dispatch
            .downcast_ref::<Registry>()?
            .data::<OtelSpan, _>(id, f)
    })
    .flatten()
}

#[must_use]
pub fn span_context(span: &nanocode_trace::Span) -> SpanContext {
    with_otel(span, OtelSpan::started)
        .flatten()
        .map_or(SpanContext::INVALID, |(ctx, _)| ctx)
}

pub fn add_link(span: &nanocode_trace::Span, link: SpanContext) {
    if !link.is_valid() {
        return;
    }
    with_otel(span, |otel| {
        otel.0.update(|slot| {
            if let Some(data) = &mut slot.data {
                match &mut data.state {
                    State::Building { builder, .. } => builder.links.push(link),
                    State::Started(started) => started.add_link(link),
                }
            }
        });
    });
}
