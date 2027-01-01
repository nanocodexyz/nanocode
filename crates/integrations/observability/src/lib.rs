#![cfg(not(target_family = "wasm"))]
#![deny(rustdoc::broken_intra_doc_links)]

extern crate self as nanocode_observability;

pub mod env_filter;
mod file;
pub mod filter;
pub mod format;
mod layer;
mod metrics;
mod model;
mod otlp;
mod otlp_http;
mod pattern;
mod protobuf;
pub mod subscriber;
mod trace;

use std::{
    borrow::Cow,
    fs::OpenOptions,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{Receiver, SyncSender, TryRecvError, TrySendError, sync_channel},
    },
    time::{Duration, Instant},
};

use nanocode_arguments::{Argument, Choice, Group, Matches, Parser};

pub use layer::{OtelLayer, OtelSpan, add_link, span_context};
pub use model::{
    Event, ExportError, KeyValue, Resource, Scope, SpanContext, SpanData, SpanKind, Status, Text,
    Value,
};
pub use otlp_http::{OtlpError, SpanExporter as OtlpSpanExporter};
pub use trace::{BatchConfig, BatchSpanProcessor, SpanExporter, SpanProcessor, Tracer};

use crate::{
    filter::{And, FilterFn, ParseError},
    format::{FmtLayer, Format},
    metrics::{Meter, MetricsFilter, MetricsLayer},
    subscriber::{Filtered, Registry},
};

pub const DEFAULT_FILTER: &str = "warn,nanocode=info,nanocode_backend_codex=info,nanocode_backend_claude=info,nanocode_claude=info,nanocode_agent=info,nanocode_code_mode=info,nanocode_subagents=info,nanocode_durability=info,nanocode=info";
pub const METRICS_TARGET: &str = "nc_metrics";
pub const TUI_TARGET: &str = "nanocode_tui";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LogFormat {
    Pretty,
    #[default]
    Compact,
    Json,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Telemetry {
    Off,
    #[default]
    Agent,
    All,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum LogOutput {
    #[default]
    Stderr,
    File(PathBuf),
    Disabled,
}

#[derive(Clone, Debug)]
pub struct ObservabilityOutputArgs {
    log_filter: Option<String>,
    log_format: LogFormat,
    log_file: Option<PathBuf>,
    telemetry: Option<Telemetry>,
    otel_endpoint: Option<String>,
    otel_environment: String,
}

const LOG_FORMATS: [LogFormat; 3] = [LogFormat::Pretty, LogFormat::Compact, LogFormat::Json];
const LOG_FORMAT_CHOICES: [Choice; 3] = [
    Choice::new("pretty"),
    Choice::new("compact"),
    Choice::new("json"),
];
const TELEMETRIES: [Telemetry; 3] = [Telemetry::Off, Telemetry::Agent, Telemetry::All];
const TELEMETRY_CHOICES: [Choice; 3] = [
    Choice::new("off").help("Record no traces or metrics"),
    Choice::new("agent")
        .help("Agent turns, model calls, tools and durable writes, plus terminal frame metrics"),
    Choice::new("all")
        .help("Agent work and a span for every terminal frame, layout, render and draw"),
];

impl ObservabilityOutputArgs {
    pub const ARGUMENTS: Group = Group::named(
        "ObservabilityOutputArgs",
        &[
            Argument::value("log_filter", "LOG_FILTER", Parser::NonEmptyText)
                .long("log")
                .env("NANOCODE_LOG")
                .global()
                .help("Tracing filter in RUST_LOG syntax for the log file and OpenTelemetry export"),
            Argument::value("log_format", "LOG_FORMAT", Parser::Choice(&LOG_FORMAT_CHOICES))
                .long("log-format")
                .env("NANOCODE_LOG_FORMAT")
                .global()
                .default("compact"),
            Argument::value("log_file", "LOG_FILE", Parser::Path)
                .long("log-file")
                .env("NANOCODE_LOG_FILE")
                .global()
                .help("Write tracing logs to this file"),
            Argument::value("telemetry", "TELEMETRY", Parser::Choice(&TELEMETRY_CHOICES))
                .long("telemetry")
                .env("NANOCODE_TELEMETRY")
                .global()
                .help(
                    "OpenTelemetry traces and metrics to record locally and export [default: agent, and off for nanocode hand]",
                ),
            Argument::value("otel_endpoint", "OTEL_ENDPOINT", Parser::NonEmptyText)
                .long("otel-endpoint")
                .env("OTEL_EXPORTER_OTLP_ENDPOINT")
                .global()
                .help("OTLP/HTTP collector base URL for trace and metric export"),
            Argument::value("otel_environment", "OTEL_ENVIRONMENT", Parser::NonEmptyText)
                .long("otel-environment")
                .env("OTEL_DEPLOYMENT_ENVIRONMENT")
                .global()
                .default("development"),
        ],
    );

    #[must_use]
    pub fn from_matches(matches: &Matches) -> Self {
        Self {
            log_filter: matches.text("log_filter"),
            log_format: LOG_FORMATS[matches.choice("log_format").expect("log_format default")],
            log_file: matches.path("log_file"),
            telemetry: matches.choice("telemetry").map(|i| TELEMETRIES[i]),
            otel_endpoint: matches.text("otel_endpoint"),
            otel_environment: matches
                .text("otel_environment")
                .expect("otel_environment default"),
        }
    }

    #[must_use]
    pub fn log_file(&self) -> Option<&Path> {
        self.log_file.as_deref()
    }

    #[must_use]
    pub fn log_filter(&self) -> Option<&str> {
        self.log_filter.as_deref()
    }

    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.otel_endpoint.is_some() || self.log_file.is_some() || self.log_filter.is_some()
    }

    #[must_use]
    pub fn builder(
        &self,
        service_name: impl Into<String>,
        service_version: impl Into<String>,
        default_output: LogOutput,
        default_telemetry: Telemetry,
    ) -> ObservabilityBuilder {
        let output = self
            .log_file
            .clone()
            .map_or(default_output, LogOutput::File);
        let mut builder = ObservabilityBuilder::new(service_name, service_version)
            .format(self.log_format)
            .output(output)
            .environment(self.otel_environment.clone())
            .telemetry(self.telemetry.unwrap_or(default_telemetry));
        if let Some(filter) = &self.log_filter {
            builder = builder
                .filter(format!("{filter},{METRICS_TARGET}=off"))
                .otel_filter(format!("{filter},{METRICS_TARGET}=info"));
        }
        if let Some(endpoint) = &self.otel_endpoint {
            builder = builder.otlp_endpoint(endpoint.clone());
        }
        builder
    }
}

#[derive(Clone, Debug)]
pub struct ObservabilityBuilder {
    filter: String,
    otel_filter: String,
    format: LogFormat,
    output: LogOutput,
    service_name: String,
    service_version: String,
    environment: Option<String>,
    otlp_endpoint: Option<String>,
    otlp_directory: Option<PathBuf>,
    telemetry: Telemetry,
    shutdown_timeout: Option<Duration>,
}

pub struct ObservabilityGuard {
    tracer_provider: Option<Tracer>,
    meter_provider: Option<Arc<Meter>>,
    shutdown_timeout: Option<Duration>,
    threads: ExporterThreads,
    _writer: Option<WriterGuard>,
}

type Start = Box<dyn FnOnce() + Send>;

#[derive(Clone)]
pub struct ExporterThreads(Arc<nanocode_sync::Slot<Vec<Start>>>);

impl ExporterThreads {
    pub fn start(&self) {
        for start in self.0.take().into_iter().flatten() {
            start();
        }
    }
}

#[derive(Debug)]
pub enum ObservabilityError {
    Filter(ParseError),
    Output(io::Error),
    LocalFile(PathBuf, io::Error),
    Otlp(OtlpError),
    OTelSdk(ExportError),
    Subscriber,
}

impl std::fmt::Display for ObservabilityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Filter(v) => write!(f, "invalid tracing filter: {v}"),
            Self::Output(v) => write!(f, "failed to open tracing output: {v}"),
            Self::LocalFile(p, v) => write!(f, "cannot write {}: {v}", p.display()),
            Self::Otlp(v) => write!(f, "failed to configure OTLP exporter: {v}"),
            Self::OTelSdk(v) => write!(
                f,
                "failed to flush or shut down the OpenTelemetry exporter: {v}"
            ),
            Self::Subscriber => f.write_str("a global tracing subscriber is already installed"),
        }
    }
}

impl std::error::Error for ObservabilityError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Filter(v) => Some(v),
            Self::Output(v) | Self::LocalFile(_, v) => Some(v),
            Self::Otlp(v) => Some(v),
            Self::OTelSdk(v) => Some(v),
            Self::Subscriber => None,
        }
    }
}

impl From<ParseError> for ObservabilityError {
    fn from(s: ParseError) -> Self {
        Self::Filter(s)
    }
}
impl From<io::Error> for ObservabilityError {
    fn from(s: io::Error) -> Self {
        Self::Output(s)
    }
}
impl From<OtlpError> for ObservabilityError {
    fn from(s: OtlpError) -> Self {
        Self::Otlp(s)
    }
}
impl From<ExportError> for ObservabilityError {
    fn from(s: ExportError) -> Self {
        Self::OTelSdk(s)
    }
}

impl ObservabilityBuilder {
    #[must_use]
    pub fn new(service_name: impl Into<String>, service_version: impl Into<String>) -> Self {
        Self {
            otel_filter: format!("{DEFAULT_FILTER},{METRICS_TARGET}=info"),
            filter: DEFAULT_FILTER.to_owned(),
            format: LogFormat::Compact,
            output: LogOutput::Stderr,
            service_name: service_name.into(),
            service_version: service_version.into(),
            environment: None,
            otlp_endpoint: None,
            otlp_directory: None,
            telemetry: Telemetry::Agent,
            shutdown_timeout: None,
        }
    }

    #[must_use]
    pub fn filter(mut self, filter: impl Into<String>) -> Self {
        self.filter = filter.into();
        self
    }

    #[must_use]
    pub fn otel_filter(mut self, filter: impl Into<String>) -> Self {
        self.otel_filter = filter.into();
        self
    }

    #[must_use]
    pub const fn format(mut self, format: LogFormat) -> Self {
        self.format = format;
        self
    }

    #[must_use]
    pub fn output(mut self, output: LogOutput) -> Self {
        self.output = output;
        self
    }

    #[must_use]
    pub fn environment(mut self, environment: impl Into<String>) -> Self {
        self.environment = Some(environment.into());
        self
    }

    #[must_use]
    pub fn otlp_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.otlp_endpoint = Some(endpoint.into().trim_end_matches('/').to_owned());
        self
    }

    #[must_use]
    pub fn otlp_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.otlp_directory = Some(directory.into());
        self
    }

    #[must_use]
    pub const fn telemetry(mut self, telemetry: Telemetry) -> Self {
        self.telemetry = telemetry;
        self
    }

    #[must_use]
    pub const fn shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_timeout = Some(timeout);
        self
    }

    pub fn install(self) -> Result<ObservabilityGuard, ObservabilityError> {
        nanocode_tls::install_default_rustls_crypto_provider();
        let (fmt_layer, writer_guard) = match self.writer()? {
            Some(output) => {
                let (writer, guard) = spawn_writer(output, 4_096)?;
                let filter = filter::scope(self.filter.as_str())?;
                let format = match self.format {
                    LogFormat::Pretty => Format::Pretty,
                    LogFormat::Compact => Format::Compact,
                    LogFormat::Json => Format::Json,
                };
                (
                    Some(Filtered::new(FmtLayer::new(format, writer), filter)),
                    Some(guard),
                )
            }
            None => (None, None),
        };
        let mut threads = Vec::new();
        let (tracer_provider, meter_provider) = match (
            self.otlp_endpoint.as_deref(),
            self.otlp_directory.as_deref(),
        ) {
            _ if self.telemetry == Telemetry::Off => (None, None),
            (endpoint, directory) if endpoint.is_some() || directory.is_some() => {
                let resource = self.resource();
                let tracer_scope = Scope {
                    name: Cow::Owned(self.service_name.clone()),
                    version: None,
                };
                let files = directory
                    .map(|dir| {
                        file::Exporters::create(dir, &resource, &tracer_scope, &mut threads)
                            .map_err(|e| ObservabilityError::LocalFile(dir.into(), e))
                    })
                    .transpose()?;
                let (traces, metrics) =
                    files.map_or((None, None), |f| (Some(f.traces), Some(f.metrics)));
                (
                    Some(tracer_provider(endpoint, traces, &resource, tracer_scope)?),
                    Some(meter_provider(endpoint, metrics, &resource, &mut threads)?),
                )
            }
            _ => (None, None),
        };
        let terminal = self.telemetry == Telemetry::All;
        let tracing_layer = tracer_provider
            .as_ref()
            .map(|provider| {
                Ok::<_, ObservabilityError>(Filtered::new(
                    OtelLayer::new(provider.clone()),
                    And(
                        filter::scope(self.otel_filter.as_str())?,
                        FilterFn(move |meta: &nanocode_trace::Metadata<'_>| {
                            meta.target() != METRICS_TARGET
                                && (terminal || !terminal_target(meta.target()))
                        }),
                    ),
                ))
            })
            .transpose()?;
        let metrics_layer = meter_provider
            .as_ref()
            .map(|provider| {
                Ok::<_, ObservabilityError>(Filtered::nested(
                    MetricsLayer::new(Arc::clone(provider)),
                    MetricsFilter,
                    And(
                        filter::scope(self.otel_filter.as_str())?,
                        FilterFn(move |meta: &nanocode_trace::Metadata<'_>| {
                            terminal || !terminal_target(meta.target())
                        }),
                    ),
                ))
            })
            .transpose()?;
        init(Registry::new([fmt_layer, tracing_layer, metrics_layer]))?;
        nanocode_trace::callsite::rebuild_interest_cache();
        Ok(ObservabilityGuard {
            tracer_provider,
            meter_provider,
            shutdown_timeout: self.shutdown_timeout,
            threads: ExporterThreads(Arc::new(nanocode_sync::Slot::new(Some(threads)))),
            _writer: writer_guard,
        })
    }

    fn writer(&self) -> Result<Option<Box<dyn Write + Send>>, ObservabilityError> {
        match &self.output {
            LogOutput::Stderr => Ok(Some(Box::new(io::stderr()))),
            LogOutput::File(path) => {
                let opened = path
                    .parent()
                    .map_or(Ok(()), std::fs::create_dir_all)
                    .and_then(|()| OpenOptions::new().create(true).append(true).open(path))
                    .map_err(|e| ObservabilityError::LocalFile(path.clone(), e))?;
                Ok(Some(Box::new(opened)))
            }
            LogOutput::Disabled => Ok(None),
        }
    }

    fn resource(&self) -> Resource {
        let mut resource = Resource::detected();
        if std::env::var_os("OTEL_SERVICE_NAME").is_none() {
            resource = resource.merge(&Resource {
                attributes: vec![KeyValue::new("service.name", self.service_name.clone())],
                schema_url: None,
            });
        }
        let mut base = Resource {
            attributes: Vec::new(),
            schema_url: Some(Cow::Borrowed("https://opentelemetry.io/schemas/1.42.0")),
        };
        base.insert(KeyValue::new(
            "service.version",
            self.service_version.clone(),
        ));
        base.insert(KeyValue::new(
            "deployment.environment.name",
            self.environment
                .clone()
                .unwrap_or_else(|| "development".to_owned()),
        ));
        base.insert(KeyValue::new("process.pid", i64::from(std::process::id())));
        if let Ok(exe) = std::env::current_exe().and_then(std::fs::canonicalize) {
            if let Some(modified) = std::fs::metadata(&exe)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|m| i64::try_from(m.as_micros()).ok())
            {
                base.insert(KeyValue::new("nanocode.executable.modified", modified));
            }
            base.insert(KeyValue::new(
                "process.executable.path",
                exe.to_string_lossy().into_owned(),
            ));
        }
        base.merge(&resource)
    }
}

fn environment_attributes() -> Resource {
    let mut resource = Resource::default();
    if let Ok(attrs) = std::env::var("OTEL_RESOURCE_ATTRIBUTES")
        && !attrs.is_empty()
    {
        for (k, v) in attrs
            .split_terminator(',')
            .filter_map(|e| e.split_once('='))
        {
            resource.insert(KeyValue::new(k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    resource
}

impl Resource {
    #[must_use]
    pub fn detected() -> Self {
        let env_attrs = environment_attributes();
        let service = std::env::var("OTEL_SERVICE_NAME")
            .ok()
            .filter(|n| !n.is_empty())
            .map(model::Value::from)
            .or_else(|| {
                env_attrs
                    .attributes
                    .iter()
                    .find(|p| p.key == "service.name")
                    .map(|p| p.value.clone())
            })
            .unwrap_or_else(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|p| {
                        p.file_name()?
                            .to_str()
                            .map(|n| format!("unknown_service:{n}"))
                    })
                    .unwrap_or_else(|| "unknown_service".to_owned())
                    .into()
            });
        let mut resource = Self::default();
        resource.insert(KeyValue::new("service.name", service));
        resource.insert(KeyValue::new("telemetry.sdk.name", "opentelemetry"));
        resource.insert(KeyValue::new("telemetry.sdk.language", "rust"));
        resource.insert(KeyValue::new("telemetry.sdk.version", "0.32.1"));
        for pair in env_attrs.attributes {
            resource.insert(pair);
        }
        resource
    }
}

pub fn init(registry: Registry) -> Result<(), ObservabilityError> {
    nanocode_trace::dispatcher::set_global_default(nanocode_trace::Dispatch::new(registry))
        .map_err(|_| ObservabilityError::Subscriber)
}

fn tracer_provider(
    endpoint: Option<&str>,
    file: Option<file::TraceProcessor>,
    resource: &Resource,
    scope: Scope,
) -> Result<Tracer, ObservabilityError> {
    let mut processors: Vec<Box<dyn SpanProcessor>> = Vec::new();
    if let Some(file) = file {
        processors.push(Box::new(file));
    }
    if let Some(endpoint) = endpoint {
        let exporter =
            OtlpSpanExporter::build(&signal_endpoint(endpoint, "traces"), resource, &scope)?;
        processors.push(Box::new(BatchSpanProcessor::new(
            exporter,
            BatchConfig::default().with_env(),
        )));
    }
    Ok(Tracer::new(processors))
}

fn meter_provider(
    endpoint: Option<&str>,
    file: Option<file::MetricExporter>,
    resource: &Resource,
    threads: &mut Vec<Start>,
) -> Result<Arc<Meter>, ObservabilityError> {
    let scope = Scope {
        name: Cow::Borrowed("tracing/tracing-opentelemetry"),
        version: Some(Cow::Borrowed("0.33.0")),
    };
    let mut meter = Meter::new();
    if let Some(file) = file {
        meter.add(Box::new(file), resource, &scope, threads);
    }
    if let Some(endpoint) = endpoint {
        let exporter = otlp_http::MetricExporter::build(&signal_endpoint(endpoint, "metrics"))?;
        meter.add(Box::new(exporter), resource, &scope, threads);
    }
    Ok(Arc::new(meter))
}

fn terminal_target(target: &str) -> bool {
    target
        .strip_prefix(TUI_TARGET)
        .is_some_and(|m| m.is_empty() || m.starts_with("::"))
}

fn signal_endpoint(endpoint: &str, signal: &str) -> String {
    let base = endpoint
        .strip_suffix("/v1/traces")
        .or_else(|| endpoint.strip_suffix("/v1/metrics"))
        .unwrap_or(endpoint);
    format!("{base}/v1/{signal}")
}

impl ObservabilityGuard {
    pub fn exporter_threads(&self) -> ExporterThreads {
        self.threads.clone()
    }

    pub fn shutdown(&mut self) -> Result<(), ObservabilityError> {
        self.threads.start();
        let timeout = self.shutdown_timeout.unwrap_or(Duration::from_secs(5));
        let tracer = self.tracer_provider.take();
        let meter = self.meter_provider.take();
        let (tracer, meter) = match (tracer, meter) {
            (Some(t), Some(m)) => std::thread::scope(|s| {
                let h = s.spawn(move || t.shutdown_with_timeout(timeout));
                let m = m.shutdown();
                (h.join().ok(), Some(m))
            }),
            (t, m) => (
                t.map(|t| t.shutdown_with_timeout(timeout)),
                m.map(|m| m.shutdown()),
            ),
        };
        tracer.transpose()?;
        meter.transpose()?;
        Ok(())
    }
}

impl Drop for ObservabilityGuard {
    fn drop(&mut self) {
        drop(self.shutdown());
    }
}

enum WriterMsg {
    Line(Vec<u8>),
    Close(SyncSender<()>),
}

#[derive(Clone)]
struct LineWriter(SyncSender<WriterMsg>);

struct WriterGuard(SyncSender<WriterMsg>);

fn spawn_writer(
    output: Box<dyn Write + Send>,
    max: usize,
) -> io::Result<(LineWriter, WriterGuard)> {
    let (tx, rx) = sync_channel(max);
    std::thread::Builder::new()
        .name("nanocode-log-writer".to_owned())
        .spawn(move || run_writer(output, &rx))?;
    Ok((LineWriter(tx.clone()), WriterGuard(tx)))
}

fn run_writer(mut output: Box<dyn Write + Send>, rx: &Receiver<WriterMsg>) {
    let closed = loop {
        let Ok(mut msg) = rx.recv() else { break None };
        let closing = loop {
            match msg {
                WriterMsg::Line(line) => drop(output.write_all(&line)),
                WriterMsg::Close(ack) => break Some(ack),
            }
            match rx.try_recv() {
                Ok(next) => msg = next,
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break None,
            }
        };
        drop(output.flush());
        if closing.is_some() {
            break closing;
        }
    };
    if let Err(e) = output.flush() {
        eprintln!("Failed to flush. Error: {e}");
    }
    if let Some(ack) = closed {
        let _ = ack.send(());
    }
}

impl format::Output for LineWriter {
    fn write_line(&self, line: &[u8]) -> io::Result<()> {
        self.0
            .send(WriterMsg::Line(line.to_vec()))
            .map_err(|_| io::Error::from(io::ErrorKind::Other))
    }
}

impl Drop for WriterGuard {
    fn drop(&mut self) {
        let (ack, rx) = sync_channel(1);
        let deadline = Instant::now() + Duration::from_millis(100);
        let mut msg = WriterMsg::Close(ack);
        loop {
            match self.0.try_send(msg) {
                Ok(()) => {
                    let _ = rx.recv_timeout(Duration::from_millis(1_000));
                    return;
                }
                Err(TrySendError::Disconnected(_)) => return,
                Err(TrySendError::Full(unsent)) if Instant::now() < deadline => {
                    msg = unsent;
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(TrySendError::Full(_)) => {
                    println!("Failed to send shutdown signal to logging worker. Error: Shutdown");
                    return;
                }
            }
        }
    }
}
