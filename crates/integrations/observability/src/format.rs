use std::{
    cell::RefCell,
    collections::BTreeMap,
    fmt::{self, Write as _},
    io,
    sync::atomic::{AtomicU64, Ordering},
    time::{Instant, UNIX_EPOCH},
};

use nanocode_sync::Atom;
use nanocode_trace::{
    Event, Level,
    field::{self, Field, FieldSet, Value, Visit},
    span::{Attributes, Record},
};
use serde::ser::{SerializeMap, SerializeSeq, Serializer as _};
use serde_json::{Serializer, Value as JsonValue};

use crate::subscriber::{Context, Layer, Scope, SpanRef};

const RESET: &str = "\x1b[0m";
const BOLD: u8 = 1;
const DIMMED: u8 = 2;
const ITALIC: u8 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Color {
    Red,
    Green,
    Yellow,
    Blue,
    Purple,
    Fixed(u8),
}

impl Color {
    pub(crate) const fn normal(self) -> Style {
        Style(0, Some(self))
    }
    pub(crate) const fn bold(self) -> Style {
        Style(BOLD, Some(self))
    }
    pub(crate) const fn paint<T: fmt::Display>(self, text: T) -> Painted<T> {
        Painted(self.normal(), text)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Style(u8, Option<Color>);

impl Style {
    pub(crate) const fn new() -> Self {
        Self(0, None)
    }
    pub(crate) const fn bold(self) -> Self {
        Self(self.0 | BOLD, self.1)
    }
    const fn dimmed(self) -> Self {
        Self(self.0 | DIMMED, self.1)
    }
    const fn italic(self) -> Self {
        Self(self.0 | ITALIC, self.1)
    }
    const fn is_plain(self) -> bool {
        self.0 == 0 && self.1.is_none()
    }
    pub(crate) const fn paint<T: fmt::Display>(self, text: T) -> Painted<T> {
        Painted(self, text)
    }
    const fn suffix(self) -> &'static str {
        if self.is_plain() { "" } else { RESET }
    }
    const fn infix(self, next: Self) -> Infix {
        Infix(self, next)
    }
}

impl fmt::Display for Style {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_plain() {
            return Ok(());
        }
        f.write_str("\x1b[")?;
        let mut sep = false;
        for (bit, code) in [(BOLD, "1"), (DIMMED, "2"), (ITALIC, "3")] {
            if self.0 & bit != 0 {
                if sep {
                    f.write_str(";")?;
                }
                sep = true;
                f.write_str(code)?;
            }
        }
        if let Some(c) = self.1 {
            if sep {
                f.write_str(";")?;
            }
            match c {
                Color::Red => f.write_str("31")?,
                Color::Green => f.write_str("32")?,
                Color::Yellow => f.write_str("33")?,
                Color::Blue => f.write_str("34")?,
                Color::Purple => f.write_str("35")?,
                Color::Fixed(n) => write!(f, "38;5;{n}")?,
            }
        }
        f.write_str("m")
    }
}

pub(crate) struct Painted<T>(Style, T);

impl<T: fmt::Display> fmt::Display for Painted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}{}", self.0, self.1, self.0.suffix())
    }
}

struct Infix(Style, Style);

impl fmt::Display for Infix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (a, b) = (self.0, self.1);
        if a == b {
            return Ok(());
        }
        if (a.0 & !b.0) != 0 || (a.1.is_some() && b.1.is_none()) {
            write!(f, "{RESET}{b}")
        } else {
            Style(a.0 ^ b.0, (a.1 != b.1).then_some(b.1).flatten()).fmt(f)
        }
    }
}

pub trait Output: Send + Sync + 'static {
    fn write_line(&self, line: &[u8]) -> io::Result<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Pretty,
    Compact,
    Json,
}

pub struct FmtLayer<O> {
    format: Format,
    ansi: bool,
    output: O,
}

impl<O: Output> FmtLayer<O> {
    pub fn new(format: Format, output: O) -> Self {
        let ansi =
            format == Format::Pretty && std::env::var("NO_COLOR").map_or(true, |v| v.is_empty());
        Self {
            format,
            ansi,
            output,
        }
    }

    fn format_fields(
        &self,
        text: &mut String,
        record: impl FnOnce(&mut dyn Visit),
        empty: bool,
    ) -> fmt::Result {
        match self.format {
            Format::Compact => {
                if !empty {
                    text.push(' ');
                }
                let mut v = FieldVisitor::new(text, true, false, false, Style::new());
                record(&mut v);
                v.finish()
            }
            Format::Pretty => {
                let mut v = FieldVisitor::new(text, empty, true, self.ansi, Style::new());
                record(&mut v);
                v.finish()
            }
            Format::Json => {
                let map = if empty {
                    BTreeMap::new()
                } else {
                    serde_json::from_str(text).map_err(|_| fmt::Error)?
                };
                let mut v = JsonVisitor(map);
                record(&mut v);
                let out = serde_json::to_string(&v.0).map_err(|_| fmt::Error)?;
                drop(v);
                if empty {
                    text.push_str(&out);
                } else {
                    *text = out;
                }
                Ok(())
            }
        }
    }

    fn span_event(
        &self,
        span: &SpanRef<'_, SpanFields>,
        ctx: &Context<'_, SpanFields>,
        timings: Option<(TimingDisplay, TimingDisplay)>,
    ) {
        let meta = span.metadata();
        let cs = meta.callsite();
        match timings {
            None => {
                let fs = FieldSet::new(&["message"], cs);
                let m = fs.iter().next().expect("message");
                let vals = [(&m, Some(&"new" as &dyn Value))];
                self.on_event(
                    &Event::new_child_of(span.id(), meta, &fs.value_set(&vals)),
                    ctx,
                );
            }
            Some((b, i)) => {
                let fs = FieldSet::new(&["message", "time.busy", "time.idle"], cs);
                let mut it = fs.iter();
                let (m, bf, if_) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
                let (b, i) = (field::display(b), field::display(i));
                let vals = [
                    (&m, Some(&"close" as &dyn Value)),
                    (&bf, Some(&b as &dyn Value)),
                    (&if_, Some(&i as &dyn Value)),
                ];
                self.on_event(
                    &Event::new_child_of(span.id(), meta, &fs.value_set(&vals)),
                    ctx,
                );
            }
        }
    }
}

pub struct SpanFields {
    fields: Atom<Option<String>>,
    timings: Timings,
}

impl SpanFields {
    fn text<R>(&self, read: impl FnOnce(Option<&str>) -> R) -> R {
        self.fields.read(|f| read(f.as_deref()))
    }
}

struct Timings {
    created: Instant,
    idle: AtomicU64,
    busy: AtomicU64,
    last: AtomicU64,
    entered: AtomicU64,
}

impl Timings {
    fn new() -> Self {
        Self {
            created: nanocode_platform::now(),
            idle: AtomicU64::new(0),
            busy: AtomicU64::new(0),
            last: AtomicU64::new(0),
            entered: AtomicU64::new(0),
        }
    }
    fn now(&self) -> u64 {
        u64::try_from(
            nanocode_platform::now()
                .saturating_duration_since(self.created)
                .as_nanos(),
        )
        .expect("span age")
    }
    fn tick(&self, counter: &AtomicU64) {
        let now = self.now();
        let last = self.last.swap(now, Ordering::AcqRel);
        counter.fetch_add(now.saturating_sub(last), Ordering::AcqRel);
    }
    fn enter(&self) {
        if self.entered.fetch_add(1, Ordering::AcqRel) == 0 {
            self.tick(&self.idle);
        }
    }
    fn exit(&self) {
        if self
            .entered
            .try_update(Ordering::AcqRel, Ordering::Acquire, |c| c.checked_sub(1))
            .expect("exit after enter")
            == 1
        {
            self.tick(&self.busy);
        }
    }
    fn close(&self) -> (TimingDisplay, TimingDisplay) {
        let idle = self.idle.load(Ordering::Acquire)
            + self.now().saturating_sub(self.last.load(Ordering::Acquire));
        (
            TimingDisplay(self.busy.load(Ordering::Acquire)),
            TimingDisplay(idle),
        )
    }
}

impl<O: Output> Layer for FmtLayer<O> {
    type Span = SpanFields;

    fn new_span(
        &self,
        attrs: &Attributes<'_>,
        _: &SpanRef<'_, SpanFields>,
        _: &Context<'_, SpanFields>,
    ) -> SpanFields {
        let mut text = String::new();
        let fields = if self
            .format_fields(&mut text, |v| attrs.record(v), true)
            .is_ok()
        {
            Some(text)
        } else {
            eprintln!(
                "[tracing-subscriber] Unable to format the following event, ignoring: {attrs:?}"
            );
            None
        };
        SpanFields {
            fields: Atom::new(fields),
            timings: Timings::new(),
        }
    }

    fn on_new_span(
        &self,
        _: &Attributes<'_>,
        span: &SpanRef<'_, SpanFields>,
        ctx: &Context<'_, SpanFields>,
    ) {
        self.span_event(span, ctx, None);
    }

    fn on_record(
        &self,
        span: &SpanRef<'_, SpanFields>,
        values: &Record<'_>,
        _: &Context<'_, SpanFields>,
    ) {
        span.data()
            .expect("span data")
            .fields
            .update(|fields| match fields {
                Some(text) => drop(self.format_fields(text, |v| values.record(v), text.is_empty())),
                None => {
                    let mut text = String::new();
                    if self
                        .format_fields(&mut text, |v| values.record(v), true)
                        .is_ok()
                    {
                        *fields = Some(text);
                    }
                }
            });
    }

    fn on_enter(&self, span: &SpanRef<'_, SpanFields>, _: &Context<'_, SpanFields>) {
        span.data().expect("span data").timings.enter();
    }

    fn on_exit(&self, span: &SpanRef<'_, SpanFields>, _: &Context<'_, SpanFields>) {
        span.data().expect("span data").timings.exit();
    }

    fn on_close(&self, span: &SpanRef<'_, SpanFields>, ctx: &Context<'_, SpanFields>) {
        self.span_event(
            span,
            ctx,
            Some(span.data().expect("span data").timings.close()),
        );
    }

    fn on_event(&self, event: &Event<'_>, ctx: &Context<'_, SpanFields>) {
        thread_local! {
            static BUFFER: RefCell<String> = const { RefCell::new(String::new()) };
        }
        BUFFER.with(|buf| {
            let mut fresh = String::new();
            let mut borrowed = buf.try_borrow_mut();
            let line = match &mut borrowed {
                Ok(b) => &mut **b,
                Err(_) => &mut fresh,
            };
            let ok = match self.format {
                Format::Compact => format_compact(ctx, line, event),
                Format::Pretty => format_pretty(ctx, line, event, self.ansi),
                Format::Json => format_json(ctx, line, event),
            };
            if ok.is_ok() {
                drop(self.output.write_line(line.as_bytes()));
            }
            line.clear();
        });
    }
}

fn current_scope<'a>(
    ctx: &Context<'a, SpanFields>,
    event: &Event<'_>,
) -> Option<Scope<'a, SpanFields>> {
    event
        .parent()
        .and_then(|id| ctx.span(id))
        .or_else(|| ctx.lookup_current())
        .map(|s| s.scope())
}

const fn level_info(level: Level) -> (&'static str, Color) {
    match level {
        Level::TRACE => ("TRACE", Color::Purple),
        Level::DEBUG => ("DEBUG", Color::Blue),
        Level::INFO => (" INFO", Color::Green),
        Level::WARN => (" WARN", Color::Yellow),
        Level::ERROR => ("ERROR", Color::Red),
    }
}

fn write_level(w: &mut String, level: Level, ansi: bool) -> fmt::Result {
    let (text, color) = level_info(level);
    if ansi {
        write!(w, "{} ", color.paint(text))
    } else {
        write!(w, "{text} ")
    }
}

fn format_compact(ctx: &Context<'_, SpanFields>, w: &mut String, event: &Event<'_>) -> fmt::Result {
    let meta = event.metadata();
    write_timestamp(w)?;
    w.push(' ');
    write_level(w, *meta.level(), false)?;
    let mut seen = false;
    for span in current_scope(ctx, event)
        .into_iter()
        .flat_map(Scope::from_root)
    {
        seen = true;
        write!(w, "{}:", span.name())?;
    }
    if seen {
        w.push(' ');
    }
    write!(w, "{}: ", meta.target())?;
    let mut v = FieldVisitor::new(w, true, false, false, Style::new());
    event.record(&mut v);
    v.finish()?;
    for span in ctx
        .event_scope(event)
        .into_iter()
        .flat_map(Scope::from_root)
    {
        if let Some(data) = span.data() {
            data.text(|t| match t {
                Some(t) if !t.is_empty() => write!(w, " {t}"),
                _ => Ok(()),
            })?;
        }
    }
    w.push('\n');
    Ok(())
}

fn format_pretty(
    ctx: &Context<'_, SpanFields>,
    w: &mut String,
    event: &Event<'_>,
    ansi: bool,
) -> fmt::Result {
    let meta = event.metadata();
    w.push_str("  ");
    if ansi {
        let d = Style::new().dimmed();
        write!(w, "{d}")?;
        write_timestamp(w)?;
        write!(w, "{} ", d.suffix())?;
    } else {
        write_timestamp(w)?;
        w.push(' ');
    }
    let style = if ansi {
        level_info(*meta.level()).1.normal()
    } else {
        Style::new()
    };
    write_level(w, *meta.level(), ansi)?;
    let ts = if ansi { style.bold() } else { style };
    write!(w, "{ts}{}{}: ", meta.target(), ts.infix(style))?;
    let mut v = FieldVisitor::new(w, true, true, ansi, style);
    event.record(&mut v);
    v.finish()?;
    w.push('\n');
    let dimmed = if ansi {
        Style::new().dimmed().italic()
    } else {
        Style::new()
    };
    if let Some(file) = meta.file() {
        write!(w, "    {} {file}", dimmed.paint("at"))?;
        if let Some(line) = meta.line() {
            write!(w, ":{line}")?;
        }
        w.push('\n');
    }
    let bold = if ansi {
        Style::new().bold()
    } else {
        Style::new()
    };
    for span in current_scope(ctx, event).into_iter().flatten() {
        let sm = span.metadata();
        write!(
            w,
            "    {} {}::{}",
            dimmed.paint("in"),
            sm.target(),
            bold.paint(sm.name())
        )?;
        span.data().expect("span data").text(|t| {
            let t = t.expect("Unable to find FormattedFields in extensions; this is a bug");
            if t.is_empty() {
                Ok(())
            } else {
                write!(w, " {} {t}", dimmed.paint("with"))
            }
        })?;
        w.push('\n');
    }
    w.push('\n');
    Ok(())
}

struct FieldVisitor<'a> {
    writer: &'a mut String,
    is_empty: bool,
    pretty: bool,
    ansi: bool,
    style: Style,
    result: fmt::Result,
}

impl<'a> FieldVisitor<'a> {
    const fn new(
        writer: &'a mut String,
        is_empty: bool,
        pretty: bool,
        ansi: bool,
        style: Style,
    ) -> Self {
        Self {
            writer,
            is_empty,
            pretty,
            ansi,
            style,
            result: Ok(()),
        }
    }
    const fn bold(&self) -> Style {
        if self.ansi {
            self.style.bold()
        } else {
            Style::new()
        }
    }
    fn pad(&mut self) -> &'static str {
        if self.is_empty {
            self.is_empty = false;
            ""
        } else if self.pretty {
            ", "
        } else {
            " "
        }
    }
    fn finish(self) -> fmt::Result {
        if self.pretty {
            self.writer.push_str(self.style.suffix());
        }
        self.result
    }
}

impl Visit for FieldVisitor<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        if self.result.is_ok() {
            if field.name() == "message" {
                self.record_debug(field, &format_args!("{value}"));
            } else {
                self.record_debug(field, &value);
            }
        }
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        match value.source() {
            Some(src) if self.pretty => {
                let (b, s) = (self.bold(), self.style);
                self.record_debug(
                    field,
                    &format_args!(
                        "{}, {b}{field}.sources{}: {}",
                        EscapeGuard(format_args!("{value}")),
                        b.infix(s),
                        ErrorSourceList(src)
                    ),
                );
            }
            Some(src) => self.record_debug(
                field,
                &format_args!(
                    "{} {}.sources={}",
                    EscapeGuard(format_args!("{value}")),
                    field.name(),
                    ErrorSourceList(src)
                ),
            ),
            None => self.record_debug(field, &EscapeGuard(format_args!("{value}"))),
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if self.result.is_err() {
            return;
        }
        let pad = self.pad();
        let name = field.name();
        let key = name.strip_prefix("r#").unwrap_or(name);
        self.result = if self.pretty {
            let (b, s) = (self.bold(), self.style);
            if name == "message" {
                write!(self.writer, "{pad}{s}{:?}", EscapeGuard(value))
            } else {
                write!(self.writer, "{pad}{b}{key}{}: {value:?}", b.infix(s))
            }
        } else if name == "message" {
            write!(self.writer, "{pad}{:?}", EscapeGuard(value))
        } else {
            write!(self.writer, "{pad}{key}={value:?}")
        };
    }
}

struct EscapeGuard<T>(T);

struct EscapingWriter<'a, 'b>(&'a mut fmt::Formatter<'b>);

impl fmt::Write for EscapingWriter<'_, '_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for c in text.chars() {
            match c {
                '\x1b' => self.0.write_str("\\x1b")?,
                '\x07' => self.0.write_str("\\x07")?,
                '\x08' => self.0.write_str("\\x08")?,
                '\x0c' => self.0.write_str("\\x0c")?,
                '\x7f' => self.0.write_str("\\x7f")?,
                '\u{80}'..='\u{9f}' => write!(self.0, "\\u{{{:x}}}", c as u32)?,
                _ => self.0.write_char(c)?,
            }
        }
        Ok(())
    }
}

impl<T: fmt::Debug> fmt::Debug for EscapeGuard<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(EscapingWriter(f), "{:?}", self.0)
    }
}

impl<T: fmt::Display> fmt::Display for EscapeGuard<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(EscapingWriter(f), "{}", self.0)
    }
}

struct ErrorSourceList<'a>(&'a (dyn std::error::Error + 'static));

impl fmt::Display for ErrorSourceList<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut list = f.debug_list();
        let mut cur = Some(self.0);
        while let Some(err) = cur {
            list.entry(&EscapeGuard(format_args!("{err}")));
            cur = err.source();
        }
        list.finish()
    }
}

struct WriteAdaptor<'a>(&'a mut String);

impl io::Write for WriteAdaptor<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let s =
            std::str::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.0.push_str(s);
        Ok(s.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn format_json(ctx: &Context<'_, SpanFields>, w: &mut String, event: &Event<'_>) -> fmt::Result {
    let mut ts = String::new();
    write_timestamp(&mut ts)?;
    let meta = event.metadata();
    let has_current = current_scope(ctx, event).is_some();
    (|| {
        let mut ser = Serializer::new(WriteAdaptor(w));
        let mut map = ser.serialize_map(None)?;
        map.serialize_entry("timestamp", &ts)?;
        map.serialize_entry("level", meta.level().as_str())?;
        map.serialize_entry("fields", &JsonEventFields(event))?;
        map.serialize_entry("target", meta.target())?;
        if has_current {
            map.serialize_entry("spans", &CurrentSpans(ctx))?;
        }
        SerializeMap::end(map)
    })()
    .map_err(|_| fmt::Error)?;
    w.push('\n');
    Ok(())
}

struct JsonEventFields<'a, 'b>(&'a Event<'b>);

impl serde::Serialize for JsonEventFields<'_, '_> {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let mut v = MapVisitor(ser.serialize_map(Some(self.0.fields().count()))?, Ok(()));
        self.0.record(&mut v);
        v.1?;
        v.0.end()
    }
}

struct MapVisitor<M: SerializeMap>(M, Result<(), M::Error>);

impl<M: SerializeMap> MapVisitor<M> {
    fn put<T: serde::Serialize + ?Sized>(&mut self, f: &Field, v: &T) {
        if self.1.is_ok() {
            self.1 = self.0.serialize_entry(f.name(), v);
        }
    }
}

impl<M: SerializeMap> Visit for MapVisitor<M> {
    fn record_bool(&mut self, f: &Field, v: bool) {
        self.put(f, &v);
    }
    fn record_u64(&mut self, f: &Field, v: u64) {
        self.put(f, &v);
    }
    fn record_i64(&mut self, f: &Field, v: i64) {
        self.put(f, &v);
    }
    fn record_f64(&mut self, f: &Field, v: f64) {
        self.put(f, &v);
    }
    fn record_str(&mut self, f: &Field, v: &str) {
        self.put(f, v);
    }
    fn record_debug(&mut self, f: &Field, v: &dyn fmt::Debug) {
        self.put(f, &format_args!("{v:?}"));
    }
}

struct CurrentSpans<'a, 'b>(&'a Context<'b, SpanFields>);

impl serde::Serialize for CurrentSpans<'_, '_> {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let mut seq = ser.serialize_seq(None)?;
        if let Some(leaf) = self.0.lookup_current() {
            for span in leaf.scope().from_root() {
                seq.serialize_element(&SerializableSpan(&span))?;
            }
        }
        seq.end()
    }
}

struct SerializableSpan<'a, 'b>(&'a SpanRef<'b, SpanFields>);

impl serde::Serialize for SerializableSpan<'_, '_> {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let mut map = ser.serialize_map(None)?;
        let fields = self.0.data().expect("span data").text(|t| {
            let t = t.expect("Unable to find FormattedFields in extensions; this is a bug");
            match serde_json::from_str::<JsonValue>(t) {
                Ok(JsonValue::Object(fields)) => fields,
                _ => panic!(
                    "span '{}' had malformed fields! this is a bug.\n  fields: {t:?}",
                    self.0.name()
                ),
            }
        });
        for (name, value) in &fields {
            map.serialize_entry(name, value)?;
        }
        map.serialize_entry("name", self.0.name())?;
        map.end()
    }
}

struct JsonVisitor<'a>(BTreeMap<&'a str, JsonValue>);

impl Visit for JsonVisitor<'_> {
    fn record_f64(&mut self, f: &Field, v: f64) {
        self.0.insert(f.name(), v.into());
    }
    fn record_i64(&mut self, f: &Field, v: i64) {
        self.0.insert(f.name(), v.into());
    }
    fn record_u64(&mut self, f: &Field, v: u64) {
        self.0.insert(f.name(), v.into());
    }
    fn record_bool(&mut self, f: &Field, v: bool) {
        self.0.insert(f.name(), v.into());
    }
    fn record_str(&mut self, f: &Field, v: &str) {
        self.0.insert(f.name(), v.into());
    }
    fn record_bytes(&mut self, f: &Field, v: &[u8]) {
        self.0.insert(f.name(), v.into());
    }
    fn record_debug(&mut self, f: &Field, v: &dyn fmt::Debug) {
        self.0.insert(
            f.name().strip_prefix("r#").unwrap_or(f.name()),
            format!("{v:?}").into(),
        );
    }
}

struct TimingDisplay(u64);

impl fmt::Display for TimingDisplay {
    #[allow(clippy::cast_precision_loss)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut t = self.0 as f64;
        for unit in ["ns", "µs", "ms", "s"] {
            if t < 10.0 {
                return write!(f, "{t:.2}{unit}");
            }
            if t < 100.0 {
                return write!(f, "{t:.1}{unit}");
            }
            if t < 1000.0 {
                return write!(f, "{t:.0}{unit}");
            }
            t /= 1_000.0;
        }
        write!(f, "{:.0}s", t * 1_000.0)
    }
}

fn write_timestamp(w: &mut String) -> fmt::Result {
    const SECS_DAY: i64 = 86_400;
    const LEAP_EPOCH: i64 = 946_684_800 + SECS_DAY * 60;
    const D400: i64 = 365 * 400 + 97;
    const D100: i64 = 365 * 100 + 24;
    const D4: i64 = 365 * 4 + 1;
    const DAYS: [i64; 12] = [31, 30, 31, 30, 31, 31, 30, 31, 30, 31, 31, 29];
    let (secs, nanos) = match nanocode_platform::system_time().duration_since(UNIX_EPOCH) {
        Ok(d) => (i64::try_from(d.as_secs()).expect("secs"), d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            let s = i64::try_from(d.as_secs()).expect("secs");
            match d.subsec_nanos() {
                0 => (-s, 0),
                n => (-s - 1, 1_000_000_000 - n),
            }
        }
    };
    let mut days = (secs - LEAP_EPOCH).div_euclid(SECS_DAY);
    let rem = (secs - LEAP_EPOCH).rem_euclid(SECS_DAY);
    let c400 = days.div_euclid(D400);
    days = days.rem_euclid(D400);
    let c100 = (days / D100).min(3);
    days -= c100 * D100;
    let c4 = (days / D4).min(24);
    days -= c4 * D4;
    let rem_y = (days / 365).min(3);
    days -= rem_y * 365;
    let mut years = rem_y + 4 * c4 + 100 * c100 + 400 * c400;
    let mut m = 0;
    while DAYS[m] <= days {
        days -= DAYS[m];
        m += 1;
    }
    let mut month = m as i64;
    if month >= 10 {
        month -= 12;
        years += 1;
    }
    let year = years + 2000;
    if year > 9_999 {
        write!(w, "+{year}")?;
    } else if year < 0 {
        write!(w, "{year:05}")?;
    } else {
        write!(w, "{year:04}")?;
    }
    write!(
        w,
        "-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}Z",
        month + 3,
        days + 1,
        rem / 3600,
        rem / 60 % 60,
        rem % 60,
        nanos / 1_000
    )
}
