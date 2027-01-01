use std::{
    fs::{DirBuilder, File, OpenOptions},
    io::{self, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use nanocode_sync::mpsc::{
    UnboundedReceiver, UnboundedSender, error::TryRecvError, unbounded_channel,
};

use crate::{
    metrics::{self, ResourceMetrics, Temporality},
    model::{ExportError, Exported, Resource, Scope, SpanData},
    trace::SpanProcessor,
};

const OTEL_BSP_MAX_QUEUE_SIZE: &str = "OTEL_BSP_MAX_QUEUE_SIZE";
const STOPPED: &str = "OTLP file exporter stopped";

pub struct Exporters {
    pub traces: TraceProcessor,
    pub metrics: MetricExporter,
}

impl Exporters {
    pub fn create(
        directory: &Path,
        resource: &Resource,
        scope: &Scope,
        threads: &mut Vec<crate::Start>,
    ) -> io::Result<Self> {
        std::fs::create_dir_all(directory)?;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let dir = directory.join(format!("{ts}-{}", std::process::id()));
        let mut builder = DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir)?;
        Ok(Self {
            traces: TraceProcessor::spawn(
                create_file(&dir.join("traces.jsonl"))?,
                max_queue_size()?,
                crate::otlp::Origin::of(resource, scope).map_err(io::Error::from)?,
                threads,
            ),
            metrics: MetricExporter {
                output: Jsonl::create(&dir.join("metrics.jsonl"), threads)?,
                json_bytes: AtomicUsize::new(0),
            },
        })
    }
}

fn spawn_thread(
    name: &'static str,
    threads: &mut Vec<crate::Start>,
    run: impl FnOnce() + Send + 'static,
) {
    threads.push(Box::new(move || {
        if let Err(e) = std::thread::Builder::new().name(name.to_owned()).spawn(run) {
            drop(write_failed(e));
        }
    }));
}

fn max_queue_size() -> io::Result<usize> {
    let invalid = |e: &dyn std::fmt::Display| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid {OTEL_BSP_MAX_QUEUE_SIZE}: {e}"),
        )
    };
    match std::env::var(OTEL_BSP_MAX_QUEUE_SIZE) {
        Ok(v) => v.parse().map_err(|e| invalid(&e)),
        Err(std::env::VarError::NotPresent) => Ok(2_048),
        Err(e) => Err(invalid(&e)),
    }
}

fn create_file(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn write_failed(error: impl std::fmt::Display) -> ExportError {
    eprintln!("nanocode: failed to write local OTLP telemetry: {error}");
    ExportError::InternalFailure(error.to_string())
}

#[derive(Debug)]
struct Jsonl(Sender<JsonlMessage>);

#[derive(Debug)]
enum JsonlMessage {
    Write(Vec<u8>, SyncSender<io::Result<()>>),
    Shutdown(SyncSender<()>),
}

impl Jsonl {
    fn create(path: &Path, threads: &mut Vec<crate::Start>) -> io::Result<Self> {
        let file = create_file(path)?;
        let (tx, rx) = mpsc::channel();
        spawn_thread("nanocode-otlp-metrics", threads, move || {
            Self::run(file, &rx)
        });
        Ok(Self(tx))
    }

    fn run(file: File, rx: &Receiver<JsonlMessage>) {
        let mut file = Some(file);
        while let Ok(msg) = rx.recv() {
            match msg {
                JsonlMessage::Write(encoded, reply) => {
                    let res = file.as_mut().map_or_else(
                        || Err(io::Error::other("OTLP file exporter is shut down")),
                        |f| f.write_all(&encoded),
                    );
                    drop(reply.send(res));
                }
                JsonlMessage::Shutdown(reply) => {
                    drop(file.take());
                    let _ = reply.send(());
                }
            }
        }
    }

    fn write(&self, mut encoded: Vec<u8>) -> Exported {
        encoded.push(b'\n');
        let (reply, resp) = mpsc::sync_channel(1);
        self.0
            .send(JsonlMessage::Write(encoded, reply))
            .map_err(|_| io::Error::other(STOPPED))
            .and_then(|()| resp.recv().map_err(|_| io::Error::other(STOPPED))?)
            .map_err(write_failed)
    }

    fn shutdown(&self) -> Exported {
        let stopped = || ExportError::InternalFailure(STOPPED.to_owned());
        let (reply, resp) = mpsc::sync_channel(1);
        self.0
            .send(JsonlMessage::Shutdown(reply))
            .map_err(|_| stopped())?;
        resp.recv().map_err(|_| stopped())
    }
}

#[derive(Debug)]
enum TraceMessage {
    Span(Vec<u8>),
    Unencoded(String),
    Shutdown(SyncSender<Exported>),
}

#[derive(Debug, Default)]
struct TraceQueue {
    capacity: usize,
    queued: AtomicUsize,
    dropped: AtomicUsize,
    closed: AtomicBool,
    span_bytes: AtomicUsize,
}

#[derive(Debug)]
pub struct TraceProcessor {
    sender: UnboundedSender<TraceMessage>,
    queue: Arc<TraceQueue>,
}

impl TraceProcessor {
    fn spawn(
        file: File,
        capacity: usize,
        origin: crate::otlp::Origin,
        threads: &mut Vec<crate::Start>,
    ) -> Self {
        let (sender, receiver) = unbounded_channel();
        let queue = Arc::new(TraceQueue {
            capacity,
            ..TraceQueue::default()
        });
        let writer_queue = Arc::clone(&queue);
        spawn_thread("nanocode-otlp-traces", threads, move || {
            TraceWriter {
                file,
                origin,
                batch: crate::otlp::Batch::default(),
                waiting: 0,
                line: Vec::new(),
                error: None,
                queue: writer_queue,
                dropped: 0,
            }
            .run(receiver);
        });
        Self { sender, queue }
    }
}

impl SpanProcessor for TraceProcessor {
    fn on_end(&self, span: SpanData) {
        if !span.context.sampled {
            return;
        }
        let cap = self.queue.capacity;
        if self
            .queue
            .queued
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |q| {
                (q < cap).then_some(q + 1)
            })
            .is_err()
        {
            self.queue.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let mut json = Vec::with_capacity(self.queue.span_bytes.load(Ordering::Relaxed));
        let msg = match crate::otlp::span(&span, &mut json) {
            Ok(()) => {
                self.queue.span_bytes.store(json.len(), Ordering::Relaxed);
                TraceMessage::Span(json)
            }
            Err(e) => TraceMessage::Unencoded(e.to_string()),
        };
        if self.sender.send(msg).is_err() {
            self.queue.queued.fetch_sub(1, Ordering::Relaxed);
            if !self.queue.closed.swap(true, Ordering::Relaxed) {
                write_failed("OTLP file exporter is shut down; later spans are not written");
            }
        }
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> Exported {
        let (reply, resp) = mpsc::sync_channel(1);
        self.sender
            .send(TraceMessage::Shutdown(reply))
            .map_err(|_| ExportError::AlreadyShutdown)?;
        resp.recv_timeout(timeout).map_err(|e| match e {
            RecvTimeoutError::Timeout => ExportError::Timeout(timeout),
            RecvTimeoutError::Disconnected => ExportError::InternalFailure(STOPPED.to_owned()),
        })?
    }
}

struct TraceWriter {
    file: File,
    origin: crate::otlp::Origin,
    batch: crate::otlp::Batch,
    waiting: usize,
    line: Vec<u8>,
    error: Option<ExportError>,
    queue: Arc<TraceQueue>,
    dropped: usize,
}

impl TraceWriter {
    fn run(mut self, mut rx: UnboundedReceiver<TraceMessage>) {
        while let Some(first) = match rx.try_recv() {
            Ok(m) => Some(m),
            Err(TryRecvError::Disconnected) => None,
            Err(TryRecvError::Empty) => {
                std::thread::yield_now();
                rx.blocking_recv()
            }
        } {
            let mut frontier = rx.len();
            let mut msg = Some(first);
            while let Some(next) = msg.take() {
                match next {
                    TraceMessage::Span(json) => {
                        self.batch.push(&json);
                        self.waiting += 1;
                    }
                    TraceMessage::Unencoded(err) => {
                        self.error.get_or_insert(write_failed(err));
                        self.waiting += 1;
                    }
                    TraceMessage::Shutdown(reply) => {
                        let res = self.finish();
                        drop(self);
                        drop(reply.send(res));
                        return reject_after_shutdown(rx);
                    }
                }
                if frontier > 0 {
                    frontier -= 1;
                    msg = rx.try_recv().ok();
                }
            }
            self.write();
        }
    }

    fn finish(&mut self) -> Exported {
        self.write();
        self.report_dropped();
        let dropped = std::mem::take(&mut self.dropped);
        match self.error.take() {
            Some(e) => Err(e),
            None if dropped > 0 => Err(ExportError::InternalFailure(format!(
                "dropped {dropped} spans because {} spans were waiting for the local OTLP file ({OTEL_BSP_MAX_QUEUE_SIZE})",
                self.queue.capacity
            ))),
            None => Ok(()),
        }
    }

    fn report_dropped(&mut self) {
        let dropped = self.queue.dropped.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            eprintln!(
                "nanocode: dropped {dropped} local OTLP spans because {} spans were waiting to be written ({OTEL_BSP_MAX_QUEUE_SIZE})",
                self.queue.capacity
            );
            self.dropped += dropped;
        }
    }

    fn write(&mut self) {
        let taken = std::mem::take(&mut self.waiting);
        if taken == 0 {
            return;
        }
        self.queue.queued.fetch_sub(taken, Ordering::Relaxed);
        if !self.batch.is_empty() {
            self.line.clear();
            self.batch.line(&self.origin, &mut self.line);
            if let Err(e) = self.file.write_all(&self.line) {
                self.error.get_or_insert(write_failed(e));
            }
        }
        self.report_dropped();
    }
}

fn reject_after_shutdown(mut rx: UnboundedReceiver<TraceMessage>) {
    rx.close();
    let mut late = 0_usize;
    while let Ok(msg) = rx.try_recv() {
        match msg {
            TraceMessage::Span(_) | TraceMessage::Unencoded(_) => late += 1,
            TraceMessage::Shutdown(reply) => {
                drop(reply.send(Err(ExportError::AlreadyShutdown)));
            }
        }
    }
    if late > 0 {
        write_failed(format!(
            "OTLP file exporter is shut down; {late} spans ended during shutdown"
        ));
    }
}

pub struct MetricExporter {
    output: Jsonl,
    json_bytes: AtomicUsize,
}

impl metrics::MetricExporter for MetricExporter {
    fn export(&self, metrics: &ResourceMetrics<'_>) -> Exported {
        let mut json = Vec::with_capacity(self.json_bytes.load(Ordering::Relaxed));
        crate::otlp::metrics(metrics, &mut json)
            .map_err(|e| ExportError::InternalFailure(e.to_string()))?;
        self.json_bytes.store(json.len(), Ordering::Relaxed);
        self.output.write(json)
    }

    fn shutdown(&self) -> Exported {
        self.output.shutdown()
    }

    fn temporality(&self) -> Temporality {
        Temporality::Cumulative
    }
}
