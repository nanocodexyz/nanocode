use crate::{
    metrics::{
        HISTOGRAM_BOUNDS, HistogramPoint, Metric, MetricData, NumberPoint, Point, ResourceMetrics,
    },
    model::{KeyValue, Resource, Scope, SpanData, Value},
    otlp::{self, unix_nanos},
};

struct Pb<'a>(&'a mut Vec<u8>);

fn varint_bytes(mut v: u64) -> ([u8; 10], usize) {
    let mut buf = [0_u8; 10];
    let mut n = 0;
    while v >= 0x80 {
        buf[n] = v as u8 | 0x80;
        v >>= 7;
        n += 1;
    }
    buf[n] = v as u8;
    (buf, n + 1)
}

impl Pb<'_> {
    fn varint(&mut self, v: u64) {
        let (buf, n) = varint_bytes(v);
        self.0.extend_from_slice(&buf[..n]);
    }

    fn key(&mut self, field: u32, wire: u64) {
        self.varint((u64::from(field) << 3) | wire);
    }

    fn msg(&mut self, field: u32, body: impl FnOnce(&mut Pb<'_>)) {
        self.key(field, 2);
        let start = self.0.len();
        body(self);
        let len = self.0.len() - start;
        let (prefix, plen) = varint_bytes(len as u64);
        self.0.extend_from_slice(&prefix[..plen]);
        self.0.copy_within(start..start + len, start + plen);
        self.0[start..start + plen].copy_from_slice(&prefix[..plen]);
    }

    fn ld(&mut self, field: u32, bytes: &[u8]) {
        self.key(field, 2);
        self.varint(bytes.len() as u64);
        self.0.extend_from_slice(bytes);
    }

    fn str(&mut self, field: u32, s: &str) {
        if !s.is_empty() {
            self.ld(field, s.as_bytes());
        }
    }

    fn bytes(&mut self, field: u32, b: &[u8]) {
        if !b.is_empty() {
            self.ld(field, b);
        }
    }

    fn varint_nz(&mut self, field: u32, v: u64) {
        if v != 0 {
            self.key(field, 0);
            self.varint(v);
        }
    }

    fn fixed64_always(&mut self, field: u32, v: u64) {
        self.key(field, 1);
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    fn fixed64(&mut self, field: u32, v: u64) {
        if v != 0 {
            self.fixed64_always(field, v);
        }
    }

    fn fixed32(&mut self, field: u32, v: u32) {
        if v != 0 {
            self.key(field, 5);
            self.0.extend_from_slice(&v.to_le_bytes());
        }
    }

    fn any(&mut self, value: &Value) {
        match value {
            Value::Bool(v) => {
                self.key(2, 0);
                self.varint(u64::from(*v));
            }
            Value::I64(v) => {
                self.key(3, 0);
                self.varint(*v as u64);
            }
            Value::F64(v) => self.fixed64_always(4, v.to_bits()),
            Value::String(v) => self.ld(1, v.as_bytes()),
            Value::Strings(vs) => self.msg(5, |p| {
                for v in vs {
                    p.msg(1, |p| p.ld(1, v.as_bytes()));
                }
            }),
        }
    }

    fn attrs<'a>(&mut self, field: u32, pairs: impl IntoIterator<Item = &'a KeyValue>) {
        for kv in pairs {
            self.msg(field, |p| {
                p.str(1, &kv.key);
                p.msg(2, |p| p.any(&kv.value));
            });
        }
    }

    fn scope(&mut self, sc: &Scope) {
        self.str(1, &sc.name);
        self.str(2, sc.version.as_deref().unwrap_or_default());
    }

    fn envelope(
        &mut self,
        res: impl FnOnce(&mut Pb<'_>),
        sc: &Scope,
        schema_url: &str,
        items: impl FnOnce(&mut Pb<'_>),
    ) {
        self.msg(1, |p| {
            p.msg(1, res);
            p.msg(2, |p| {
                p.msg(1, |p| p.scope(sc));
                items(p);
            });
            p.str(3, schema_url);
        });
    }
}

#[derive(Debug)]
pub(crate) struct Origin {
    resource: Vec<u8>,
    schema_url: String,
    scope: Scope,
}

impl Origin {
    pub(crate) fn of(res: &Resource, sc: &Scope) -> Self {
        let mut resource = Vec::new();
        Pb(&mut resource).attrs(1, &res.attributes);
        Self {
            resource,
            schema_url: res.schema_url.as_deref().unwrap_or_default().to_owned(),
            scope: sc.clone(),
        }
    }
}

pub(crate) fn traces(out: &mut Vec<u8>, origin: &Origin, batch: &[SpanData]) {
    Pb(out).envelope(
        |p| p.0.extend_from_slice(&origin.resource),
        &origin.scope,
        &origin.schema_url,
        |p| {
            for data in batch {
                p.msg(2, |p| span(p, data));
            }
        },
    );
}

fn span(p: &mut Pb<'_>, data: &SpanData) {
    let ctx = &data.context;
    p.bytes(1, &ctx.trace_id.to_be_bytes());
    p.bytes(2, &ctx.span_id.to_be_bytes());
    if data.parent_span_id != 0 {
        p.bytes(4, &data.parent_span_id.to_be_bytes());
    }
    p.str(5, &data.name);
    p.varint_nz(6, i64::from(otlp::kind(data.kind)) as u64);
    p.fixed64(7, unix_nanos(data.start_time));
    p.fixed64(8, unix_nanos(data.end_time));
    p.attrs(9, &data.attributes);
    p.varint_nz(10, u64::from(data.dropped_attributes_count));
    for ev in &data.events {
        p.msg(11, |p| {
            p.fixed64(1, unix_nanos(ev.timestamp));
            p.str(2, &ev.name);
            p.attrs(3, &ev.attributes);
            p.varint_nz(4, u64::from(ev.dropped_attributes_count));
        });
    }
    p.varint_nz(12, u64::from(data.dropped_events_count));
    for linked in &data.links {
        p.msg(13, |p| {
            p.bytes(1, &linked.trace_id.to_be_bytes());
            p.bytes(2, &linked.span_id.to_be_bytes());
            p.fixed32(6, otlp::flags(linked));
        });
    }
    p.varint_nz(14, u64::from(data.dropped_links_count));
    let (desc, code) = otlp::status(&data.status);
    p.msg(15, |p| {
        p.str(2, desc);
        p.varint_nz(3, i64::from(code) as u64);
    });
    p.fixed32(16, otlp::flags(ctx));
}

pub(crate) fn metrics(out: &mut Vec<u8>, m: &ResourceMetrics<'_>) {
    Pb(out).envelope(
        |p| p.attrs(1, &m.resource.attributes),
        m.scope,
        m.resource.schema_url.as_deref().unwrap_or_default(),
        |p| {
            for item in &m.metrics {
                p.msg(2, |p| metric(p, item));
            }
        },
    );
}

fn metric(p: &mut Pb<'_>, m: &Metric) {
    p.str(1, &m.name);
    match &m.data {
        MetricData::Gauge {
            points,
            start,
            time,
        } => {
            let times = (unix_nanos(*start), unix_nanos(*time));
            p.msg(5, |p| {
                for pt in points {
                    p.msg(1, |p| number_point(p, pt, times));
                }
            });
        }
        MetricData::Sum {
            points,
            start,
            time,
            delta,
            monotonic,
        } => {
            let times = (unix_nanos(*start), unix_nanos(*time));
            p.msg(7, |p| {
                for pt in points {
                    p.msg(1, |p| number_point(p, pt, times));
                }
                p.varint_nz(2, i64::from(otlp::temporality(*delta)) as u64);
                p.varint_nz(3, u64::from(*monotonic));
            });
        }
        MetricData::Histogram {
            points,
            start,
            time,
            delta,
        } => {
            let times = (unix_nanos(*start), unix_nanos(*time));
            p.msg(9, |p| {
                for pt in points {
                    p.msg(1, |p| histogram_point(p, pt, times));
                }
                p.varint_nz(2, i64::from(otlp::temporality(*delta)) as u64);
            });
        }
    }
}

fn number_point(p: &mut Pb<'_>, pt: &NumberPoint, (start, time): (u64, u64)) {
    p.fixed64(2, start);
    p.fixed64(3, time);
    match pt.value {
        Point::Double(v) => p.fixed64_always(4, v.to_bits()),
        Point::Int(v) => p.fixed64_always(6, v as u64),
    }
    p.attrs(7, &pt.attributes);
}

fn histogram_point(p: &mut Pb<'_>, pt: &HistogramPoint, (start, time): (u64, u64)) {
    p.fixed64(2, start);
    p.fixed64(3, time);
    p.fixed64(4, pt.count);
    p.fixed64_always(5, pt.sum.to_bits());
    p.msg(6, |p| {
        for c in &pt.bucket_counts {
            p.0.extend_from_slice(&c.to_le_bytes());
        }
    });
    p.msg(7, |p| {
        for b in &HISTOGRAM_BOUNDS {
            p.0.extend_from_slice(&b.to_bits().to_le_bytes());
        }
    });
    p.attrs(9, &pt.attributes);
    p.fixed64_always(11, pt.min.to_bits());
    p.fixed64_always(12, pt.max.to_bits());
}
