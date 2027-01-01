use std::{
    io::Write as _,
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    metrics::{
        HISTOGRAM_BOUNDS, HistogramPoint, Metric, MetricData, NumberPoint, Point, ResourceMetrics,
    },
    model::{Event, KeyValue, Resource, Scope, SpanContext, SpanData, SpanKind, Status, Value},
};

pub(crate) const fn kind(kind: SpanKind) -> i32 {
    match kind {
        SpanKind::Internal => 1,
        SpanKind::Server => 2,
        SpanKind::Client => 3,
        SpanKind::Producer => 4,
        SpanKind::Consumer => 5,
    }
}

pub(crate) fn status(status: &Status) -> (&str, i32) {
    match status {
        Status::Unset => ("", 0),
        Status::Ok => ("", 1),
        Status::Error(desc) => (desc, 2),
    }
}

pub(crate) const fn flags(ctx: &SpanContext) -> u32 {
    0x100 | (ctx.sampled as u32)
}

pub(crate) const fn temporality(delta: bool) -> i32 {
    if delta { 1 } else { 2 }
}

pub(crate) fn unix_nanos(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

pub(crate) fn unsigned_integer(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    let ok = matches!(b, [b'0'])
        || matches!(b, [first, ..] if *first != b'0' && b.iter().all(u8::is_ascii_digit));
    ok.then(|| text.parse().ok()).flatten()
}

fn string(json: &mut Vec<u8>, text: &str) {
    let _ = serde_json::to_writer(json, text);
}

fn hex(json: &mut Vec<u8>, bytes: &[u8]) {
    json.push(b'"');
    for b in bytes {
        let _ = write!(json, "{b:02x}");
    }
    json.push(b'"');
}

fn float(json: &mut Vec<u8>, value: f64) -> serde_json::Result<()> {
    serde_json::to_writer(json, &value)
}

fn listed<T>(
    json: &mut Vec<u8>,
    items: impl IntoIterator<Item = T>,
    mut f: impl FnMut(&mut Vec<u8>, T) -> serde_json::Result<()>,
) -> serde_json::Result<()> {
    json.push(b'[');
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            json.push(b',');
        }
        f(json, item)?;
    }
    json.push(b']');
    Ok(())
}

fn text_val(json: &mut Vec<u8>, value: &str) {
    json.extend_from_slice(br#"{"stringValue":"#);
    string(json, value);
    json.push(b'}');
}

fn any(json: &mut Vec<u8>, value: &Value, integers: bool) -> serde_json::Result<()> {
    match value {
        Value::Bool(v) => {
            let _ = write!(json, r#"{{"boolValue":{v}}}"#);
        }
        Value::I64(v) => {
            let _ = write!(json, r#"{{"intValue":"{v}"}}"#);
        }
        Value::F64(v) => {
            json.extend_from_slice(br#"{"doubleValue":"#);
            float(json, *v)?;
            json.push(b'}');
        }
        Value::String(v) => {
            if integers && let Some(n) = unsigned_integer(v) {
                let _ = write!(json, r#"{{"intValue":"{n}"}}"#);
            } else {
                text_val(json, v);
            }
        }
        Value::Strings(vs) => {
            json.extend_from_slice(br#"{"arrayValue":{"values":"#);
            listed(json, vs, |j, s| {
                text_val(j, s);
                Ok(())
            })?;
            json.extend_from_slice(b"}}");
        }
    }
    Ok(())
}

fn attributes<'a>(
    json: &mut Vec<u8>,
    pairs: impl IntoIterator<Item = &'a KeyValue>,
    integers: bool,
) -> serde_json::Result<()> {
    listed(json, pairs, |j, kv| {
        j.extend_from_slice(br#"{"key":"#);
        string(j, &kv.key);
        j.extend_from_slice(br#","value":"#);
        any(j, &kv.value, integers)?;
        j.push(b'}');
        Ok(())
    })
}

fn event(json: &mut Vec<u8>, ev: &Event) -> serde_json::Result<()> {
    let _ = write!(
        json,
        r#"{{"timeUnixNano":"{}","name":"#,
        unix_nanos(ev.timestamp)
    );
    string(json, &ev.name);
    json.extend_from_slice(br#","attributes":"#);
    attributes(json, &ev.attributes, false)?;
    let _ = write!(
        json,
        r#","droppedAttributesCount":{}}}"#,
        ev.dropped_attributes_count
    );
    Ok(())
}

fn link(json: &mut Vec<u8>, ctx: &SpanContext) {
    json.extend_from_slice(br#"{"traceId":"#);
    hex(json, &ctx.trace_id.to_be_bytes());
    json.extend_from_slice(br#","spanId":"#);
    hex(json, &ctx.span_id.to_be_bytes());
    let _ = write!(
        json,
        r#","traceState":"","attributes":[],"droppedAttributesCount":0,"flags":{}}}"#,
        flags(ctx)
    );
}

pub(crate) fn span(data: &SpanData, json: &mut Vec<u8>) -> serde_json::Result<()> {
    let ctx = &data.context;
    let (msg, code) = status(&data.status);
    json.extend_from_slice(br#"{"traceId":"#);
    hex(json, &ctx.trace_id.to_be_bytes());
    json.extend_from_slice(br#","spanId":"#);
    hex(json, &ctx.span_id.to_be_bytes());
    json.extend_from_slice(br#","traceState":"","parentSpanId":"#);
    if data.parent_span_id == 0 {
        json.extend_from_slice(br#""""#);
    } else {
        hex(json, &data.parent_span_id.to_be_bytes());
    }
    let _ = write!(json, r#","flags":{},"name":"#, flags(ctx));
    string(json, &data.name);
    let _ = write!(
        json,
        r#","kind":{},"startTimeUnixNano":"{}","endTimeUnixNano":"{}","attributes":"#,
        kind(data.kind),
        unix_nanos(data.start_time),
        unix_nanos(data.end_time)
    );
    attributes(json, &data.attributes, true)?;
    let _ = write!(
        json,
        r#","droppedAttributesCount":{},"events":"#,
        data.dropped_attributes_count
    );
    listed(json, &data.events, event)?;
    let _ = write!(
        json,
        r#","droppedEventsCount":{},"links":"#,
        data.dropped_events_count
    );
    listed(json, &data.links, |j, c| {
        link(j, c);
        Ok(())
    })?;
    let _ = write!(
        json,
        r#","droppedLinksCount":{},"status":{{"message":"#,
        data.dropped_links_count
    );
    string(json, msg);
    let _ = write!(json, r#","code":{code}}}}}"#);
    Ok(())
}

fn resource(json: &mut Vec<u8>, res: &Resource) -> serde_json::Result<()> {
    json.extend_from_slice(br#"{"attributes":"#);
    attributes(json, &res.attributes, false)?;
    json.extend_from_slice(br#","droppedAttributesCount":0,"entityRefs":[]}"#);
    Ok(())
}

fn scope(json: &mut Vec<u8>, sc: &Scope) {
    json.extend_from_slice(br#"{"name":"#);
    string(json, &sc.name);
    json.extend_from_slice(br#","version":"#);
    string(json, sc.version.as_deref().unwrap_or_default());
    json.extend_from_slice(br#","attributes":[],"droppedAttributesCount":0}"#);
}

#[derive(Debug)]
pub(crate) struct Origin {
    resource: Vec<u8>,
    schema_url: Vec<u8>,
    scope: Vec<u8>,
}

impl Origin {
    pub(crate) fn of(res: &Resource, sc: &Scope) -> serde_json::Result<Self> {
        let mut r = Vec::new();
        resource(&mut r, res)?;
        let mut schema_url = Vec::new();
        string(
            &mut schema_url,
            res.schema_url.as_deref().unwrap_or_default(),
        );
        let mut s = Vec::new();
        scope(&mut s, sc);
        Ok(Self {
            resource: r,
            schema_url,
            scope: s,
        })
    }
}

#[derive(Default)]
pub(crate) struct Batch {
    spans: Vec<u8>,
}

impl Batch {
    pub(crate) const fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    pub(crate) fn push(&mut self, span: &[u8]) {
        if !self.spans.is_empty() {
            self.spans.push(b',');
        }
        self.spans.extend_from_slice(span);
    }

    pub(crate) fn line(&mut self, origin: &Origin, line: &mut Vec<u8>) {
        line.extend_from_slice(br#"{"resourceSpans":[{"resource":"#);
        line.extend_from_slice(&origin.resource);
        line.extend_from_slice(br#","scopeSpans":[{"scope":"#);
        line.extend_from_slice(&origin.scope);
        line.extend_from_slice(br#","spans":["#);
        line.extend_from_slice(&self.spans);
        line.extend_from_slice(br#"],"schemaUrl":""}],"schemaUrl":"#);
        line.extend_from_slice(&origin.schema_url);
        line.extend_from_slice(b"}]}\n");
        self.spans.clear();
    }
}

pub(crate) fn metrics(m: &ResourceMetrics<'_>, json: &mut Vec<u8>) -> serde_json::Result<()> {
    json.extend_from_slice(br#"{"resourceMetrics":[{"resource":"#);
    resource(json, m.resource)?;
    json.extend_from_slice(br#","scopeMetrics":[{"scope":"#);
    scope(json, m.scope);
    json.extend_from_slice(br#","metrics":"#);
    listed(json, &m.metrics, metric)?;
    json.extend_from_slice(br#","schemaUrl":""}],"schemaUrl":"#);
    string(json, m.resource.schema_url.as_deref().unwrap_or_default());
    json.extend_from_slice(b"}]}");
    Ok(())
}

fn metric(json: &mut Vec<u8>, m: &Metric) -> serde_json::Result<()> {
    json.extend_from_slice(br#"{"name":"#);
    string(json, &m.name);
    json.extend_from_slice(br#","description":"","unit":"","metadata":[],"#);
    match &m.data {
        MetricData::Gauge {
            points,
            start,
            time,
        } => {
            let span = (unix_nanos(*start), unix_nanos(*time));
            json.extend_from_slice(br#""gauge":{"dataPoints":"#);
            listed(json, points, |j, p| number_point(j, p, span))?;
            json.push(b'}');
        }
        MetricData::Sum {
            points,
            start,
            time,
            delta,
            monotonic,
        } => {
            let span = (unix_nanos(*start), unix_nanos(*time));
            json.extend_from_slice(br#""sum":{"dataPoints":"#);
            listed(json, points, |j, p| number_point(j, p, span))?;
            let _ = write!(
                json,
                r#","aggregationTemporality":{},"isMonotonic":{monotonic}}}"#,
                temporality(*delta)
            );
        }
        MetricData::Histogram {
            points,
            start,
            time,
            delta,
        } => {
            let span = (unix_nanos(*start), unix_nanos(*time));
            json.extend_from_slice(br#""histogram":{"dataPoints":"#);
            listed(json, points, |j, p| histogram_point(j, p, span))?;
            let _ = write!(
                json,
                r#","aggregationTemporality":{}}}"#,
                temporality(*delta)
            );
        }
    }
    json.push(b'}');
    Ok(())
}

fn number_point(
    json: &mut Vec<u8>,
    p: &NumberPoint,
    (start, time): (u64, u64),
) -> serde_json::Result<()> {
    json.extend_from_slice(br#"{"attributes":"#);
    attributes(json, &p.attributes, false)?;
    let _ = write!(
        json,
        r#","startTimeUnixNano":"{start}","timeUnixNano":"{time}","exemplars":[],"flags":0,"#
    );
    match p.value {
        Point::Double(v) => {
            json.extend_from_slice(br#""asDouble":"#);
            float(json, v)?;
        }
        Point::Int(v) => {
            let _ = write!(json, r#""asInt":"{v}""#);
        }
    }
    json.push(b'}');
    Ok(())
}

fn histogram_point(
    json: &mut Vec<u8>,
    p: &HistogramPoint,
    (start, time): (u64, u64),
) -> serde_json::Result<()> {
    json.extend_from_slice(br#"{"attributes":"#);
    attributes(json, &p.attributes, false)?;
    let _ = write!(
        json,
        r#","startTimeUnixNano":"{start}","timeUnixNano":"{time}","count":"{}","sum":"#,
        p.count
    );
    float(json, p.sum)?;
    json.extend_from_slice(br#","bucketCounts":"#);
    listed(json, &p.bucket_counts, |j, c| {
        let _ = write!(j, r#""{c}""#);
        Ok(())
    })?;
    json.extend_from_slice(br#","explicitBounds":"#);
    listed(json, &HISTOGRAM_BOUNDS, |j, b| float(j, *b))?;
    json.extend_from_slice(br#","exemplars":[],"flags":0,"min":"#);
    float(json, p.min)?;
    json.extend_from_slice(br#","max":"#);
    float(json, p.max)?;
    json.push(b'}');
    Ok(())
}
