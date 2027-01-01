use std::{
    env,
    str::FromStr,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use nanocode_http::{
    blocking::{Client, Response},
    header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, USER_AGENT},
};

use crate::{
    metrics::{self, ResourceMetrics, Temporality},
    model::{ExportError, Exported, Resource, Scope, SpanData, Value},
    protobuf,
};

const OTEL_METRICS_TEMPORALITY: &str = "OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE";

#[derive(Debug)]
pub enum OtlpError {
    Endpoint {
        endpoint: String,
        reason: String,
    },
    Compression {
        variable: &'static str,
        value: String,
    },
    Temporality {
        variable: &'static str,
        value: String,
    },
}

impl std::fmt::Display for OtlpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Endpoint { endpoint, reason } => {
                write!(f, "invalid URI {endpoint}. Reason {reason}")
            }
            Self::Compression { variable, value } => write!(
                f,
                "unsupported compression algorithm '{value}' in {variable}: OTLP is sent uncompressed"
            ),
            Self::Temporality { variable, value } => write!(
                f,
                "{variable}: Invalid value '{value}'. Expected: cumulative, delta, or lowmemory"
            ),
        }
    }
}

impl std::error::Error for OtlpError {}

#[derive(Debug)]
struct Http {
    client: Client,
    url: String,
    headers: HeaderMap,
    body_bytes: AtomicUsize,
}

impl Http {
    fn build(
        headers_var: &'static str,
        comp_var: &'static str,
        endpoint: &str,
    ) -> Result<Self, OtlpError> {
        let client = Client::builder()
            .default_headers(nanocode_http::accept_encoding(HeaderMap::new()))
            .build()
            .expect("blocking HTTP client");
        let url = nanocode_http::types::Uri::from_str(endpoint)
            .map_err(|e| OtlpError::Endpoint {
                endpoint: endpoint.to_owned(),
                reason: e.to_string(),
            })?
            .to_string();
        for variable in [comp_var, "OTEL_EXPORTER_OTLP_COMPRESSION"] {
            if let Ok(value) = env::var(variable) {
                return Err(OtlpError::Compression { variable, value });
            }
        }
        Ok(Self {
            client,
            url,
            headers: headers(headers_var),
            body_bytes: AtomicUsize::new(0),
        })
    }

    fn body(&self) -> Vec<u8> {
        Vec::with_capacity(self.body_bytes.load(Ordering::Relaxed))
    }

    fn post(&self, body: Vec<u8>) -> Exported {
        self.body_bytes.store(body.len(), Ordering::Relaxed);
        let resp = self
            .client
            .post(&self.url)
            .headers(self.headers.clone())
            .body(body)
            .send()
            .and_then(Response::error_for_status)
            .map_err(export_failure)?;
        let coding = nanocode_http::FlateCoding::from_headers(resp.headers());
        let body = resp.bytes().map_err(export_failure)?;
        coding.map_or(Ok(()), |coding| {
            nanocode_http::decode_body(coding, &body)
                .map(drop)
                .map_err(|_| {
                    ExportError::InternalFailure(
                        "HTTP export failed: error decoding response body".to_owned(),
                    )
                })
        })
    }
}

fn export_failure(e: nanocode_http::Error) -> ExportError {
    ExportError::InternalFailure(format!("HTTP export failed: {}", e.without_url()))
}

fn headers(signal_var: &'static str) -> HeaderMap {
    let mut map = HeaderMap::new();
    map.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-protobuf"),
    );
    map.insert(
        USER_AGENT,
        HeaderValue::from_static("OTel-OTLP-Exporter-Rust/0.32.0"),
    );
    let Ok(input) = env::var(signal_var).or_else(|_| env::var("OTEL_EXPORTER_OTLP_HEADERS")) else {
        return map;
    };
    for (name, val) in input
        .split_terminator(',')
        .map(str::trim)
        .filter_map(|p| p.split_once('='))
    {
        let name = name.trim();
        let val = percent_decoded(val.trim()).unwrap_or_else(|| val.to_owned());
        if !name.is_empty()
            && !val.is_empty()
            && let (Ok(n), Ok(v)) = (HeaderName::from_str(name), HeaderValue::from_str(&val))
        {
            map.insert(n, v);
        }
    }
    map
}

fn percent_decoded(value: &str) -> Option<String> {
    let mut out = String::with_capacity(value.len());
    let mut pending = Vec::new();
    let mut chars = value.chars();
    loop {
        let ch = chars.next();
        if ch == Some('%') {
            let (a, b) = (chars.next()?, chars.next()?);
            let byte = u8::from_str_radix(&format!("{a}{b}"), 16).ok()?;
            pending.push(byte);
            continue;
        }
        if !pending.is_empty() {
            out.push_str(std::str::from_utf8(&pending).ok()?);
            pending.clear();
        }
        match ch {
            Some(c) => out.push(c),
            None => return Some(out),
        }
    }
}

#[derive(Debug)]
pub struct SpanExporter {
    http: Http,
    origin: protobuf::Origin,
}

impl SpanExporter {
    pub fn build(endpoint: &str, resource: &Resource, scope: &Scope) -> Result<Self, OtlpError> {
        Ok(Self {
            http: Http::build(
                "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
                "OTEL_EXPORTER_OTLP_TRACES_COMPRESSION",
                endpoint,
            )?,
            origin: protobuf::Origin::of(resource, scope),
        })
    }
}

impl crate::trace::SpanExporter for SpanExporter {
    fn export(&self, mut batch: Vec<SpanData>) -> Exported {
        for span in &mut batch {
            for attr in &mut span.attributes {
                if let Value::String(text) = &attr.value
                    && let Some(n) = crate::otlp::unsigned_integer(text)
                {
                    attr.value = Value::I64(n);
                }
            }
        }
        let mut body = self.http.body();
        protobuf::traces(&mut body, &self.origin, &batch);
        self.http.post(body)
    }
}

#[derive(Debug)]
pub(crate) struct MetricExporter {
    http: Http,
    temporality: Temporality,
    shut_down: AtomicBool,
}

impl MetricExporter {
    pub(crate) fn build(endpoint: &str) -> Result<Self, OtlpError> {
        let temporality = match env::var(OTEL_METRICS_TEMPORALITY) {
            Ok(value) => value.parse().map_err(|()| OtlpError::Temporality {
                variable: OTEL_METRICS_TEMPORALITY,
                value,
            })?,
            Err(_) => Temporality::default(),
        };
        Ok(Self {
            http: Http::build(
                "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
                "OTEL_EXPORTER_OTLP_METRICS_COMPRESSION",
                endpoint,
            )?,
            temporality,
            shut_down: AtomicBool::new(false),
        })
    }
}

impl metrics::MetricExporter for MetricExporter {
    fn export(&self, metrics: &ResourceMetrics<'_>) -> Exported {
        if self.shut_down.load(Ordering::Acquire) {
            return Err(ExportError::InternalFailure(
                "Exporter already shutdown".to_owned(),
            ));
        }
        let mut body = self.http.body();
        protobuf::metrics(&mut body, metrics);
        self.http.post(body)
    }

    fn shutdown(&self) -> Exported {
        self.shut_down.store(true, Ordering::Release);
        Ok(())
    }

    fn temporality(&self) -> Temporality {
        self.temporality
    }
}
