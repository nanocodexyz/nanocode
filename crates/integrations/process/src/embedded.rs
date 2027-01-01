use super::process;
use nanocode_io::{AsyncRead, ReadBuf};
use nanocode_sync::{mpsc, oneshot};
use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};

pub type Sink = Box<dyn FnMut(&[u8]) -> io::Result<()> + Send>;

pub struct Contained {
    pub script: String,
    pub workdir: PathBuf,
    pub environment: Vec<(OsString, OsString)>,
    pub stdout: Sink,
    pub stderr: Sink,
    pub login: bool,
    pub ended: Box<dyn FnOnce(io::Result<i32>) + Send>,
}

pub trait Running: Send + Sync {
    fn interrupt(&self);
    fn stop(&self);
}

pub trait Embedded: Send + Sync {
    fn contains(&self, script: &str, environment: &[(OsString, OsString)]) -> bool;
    fn start(&self, run: Contained) -> io::Result<Arc<dyn Running>>;
}

static EMBEDDED: OnceLock<Arc<dyn Embedded>> = OnceLock::new();

pub fn embed(shell: Arc<dyn Embedded>) -> Result<(), Arc<dyn Embedded>> {
    EMBEDDED.set(shell)
}

pub(crate) struct Reader {
    chunks: mpsc::Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    read: usize,
}

impl Reader {
    fn take_slice(&mut self, max: usize) -> &[u8] {
        let start = self.read;
        let end = self.chunk.len().min(start + max);
        self.read = end;
        &self.chunk[start..end]
    }
}

impl AsyncRead for Reader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        while self.read == self.chunk.len() {
            match self.chunks.poll_recv(cx) {
                Poll::Ready(Some(chunk)) => (self.chunk, self.read) = (chunk, 0),
                Poll::Ready(None) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
        let slice = self.take_slice(buffer.remaining());
        buffer.put_slice(slice);
        Poll::Ready(Ok(()))
    }
}

impl process::Ready for Reader {
    fn ready(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>> {
        while self.read == self.chunk.len() {
            match self.chunks.try_recv() {
                Ok(chunk) => (self.chunk, self.read) = (chunk, 0),
                Err(mpsc::error::TryRecvError::Empty) => return Ok(None),
                Err(mpsc::error::TryRecvError::Disconnected) => return Ok(Some(0)),
            }
        }
        let slice = self.take_slice(buffer.len());
        let n = slice.len();
        buffer[..n].copy_from_slice(slice);
        Ok(Some(n))
    }

    fn open(&self) -> process::Open {
        process::Open::none()
    }
}

fn sink(written: mpsc::Sender<Vec<u8>>) -> Sink {
    Box::new(move |bytes: &[u8]| {
        written
            .blocking_send(bytes.to_vec())
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
    })
}

fn stream() -> (mpsc::Sender<Vec<u8>>, Reader) {
    let (written, chunks) = mpsc::channel(1);
    (
        written,
        Reader {
            chunks,
            chunk: Vec::new(),
            read: 0,
        },
    )
}

fn start_embedded(
    embedded: &Arc<dyn Embedded>,
    script: &str,
    workdir: &Path,
    environment: &[(OsString, OsString)],
    login: bool,
    stdout: Sink,
    stderr: Sink,
) -> Option<(Arc<dyn Running>, oneshot::Receiver<io::Result<i32>>)> {
    let (exit, exited) = oneshot::channel();
    let running = embedded
        .start(Contained {
            script: script.to_owned(),
            workdir: workdir.to_owned(),
            environment: environment.to_vec(),
            stdout,
            stderr,
            login,
            ended: Box::new(move |status| drop(exit.send(status))),
        })
        .inspect_err(
            |error| nanocode_trace::warn!(%error, "the shell did not start in this process"),
        )
        .ok()?;
    Some((running, exited))
}

pub(crate) enum Streams {
    Apart,
    InOrder,
}

pub(crate) fn spawn(
    script: &str,
    workdir: &Path,
    environment: &[(OsString, OsString)],
    login: bool,
    streams: Streams,
) -> Option<process::SpawnedProcess> {
    let embedded = EMBEDDED.get()?;
    if !embedded.contains(script, environment) {
        return None;
    }
    let (out, err, output) = match streams {
        Streams::Apart => {
            let ((out, stdout), (err, stderr)) = (stream(), stream());
            (
                sink(out),
                sink(err),
                process::ProcessOutput::Streams { stdout, stderr },
            )
        }
        Streams::InOrder => {
            let (written, both) = stream();
            (
                sink(written.clone()),
                sink(written),
                process::ProcessOutput::Stream(both),
            )
        }
    };
    let (running, exited) =
        start_embedded(embedded, script, workdir, environment, login, out, err)?;
    let child =
        process::ProcessChild::served(process::ProcessGroupGuard::embedded(running), exited);
    Some(process::SpawnedProcess {
        process_group: child.process_group(),
        child,
        stdin: None,
        output,
    })
}

pub(crate) struct Output {
    pub status: io::Result<i32>,
    pub stdout: Vec<u8>,
    pub stderr: bool,
}

pub(crate) async fn output(
    script: &str,
    workdir: &Path,
    environment: &[(OsString, OsString)],
) -> Option<Output> {
    let embedded = EMBEDDED.get()?;
    let (written, mut chunks) = mpsc::unbounded_channel::<Vec<u8>>();
    let complained = Arc::new(AtomicBool::new(false));
    let noted = Arc::clone(&complained);
    let (_running, exited) = start_embedded(
        embedded,
        script,
        workdir,
        environment,
        false,
        Box::new(move |bytes: &[u8]| {
            written
                .send(bytes.to_vec())
                .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))
        }),
        Box::new(move |bytes: &[u8]| {
            if !bytes.is_empty() {
                noted.store(true, Ordering::Relaxed);
            }
            Ok(())
        }),
    )?;
    let status = exited.await.ok()?;
    let mut stdout = Vec::new();
    while let Ok(chunk) = chunks.try_recv() {
        stdout.extend_from_slice(&chunk);
    }
    Some(Output {
        status,
        stdout,
        stderr: complained.load(Ordering::Relaxed),
    })
}
