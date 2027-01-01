use super::selection::{self, Shell};
use nanocode_executor::{
    JoinHandle,
    process::{ChildStderr, ChildStdout, Command},
};
use nanocode_io::{AsyncRead, AsyncReadExt};
use nanocode_process_contracts::{LastActivity, MIN_REDACTED_SECRET_BYTES, REDACTED, Redactor};
use nanocode_sync::{Actor, Stopped, mpsc, oneshot};
#[cfg(unix)]
use nanocode_sys::libc;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use std::{
    env,
    ffi::{OsStr, OsString},
    io::{self, Read as _, Write as _},
    path::Path,
    process::{ExitStatus, Stdio},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub(super) const READ_BUFFER_LENGTH: usize = 8 * 1024;
const REAP_POLL_INTERVAL: Duration = Duration::from_millis(10);
const SENSITIVE_ENV_PARTS: [&str; 3] = ["KEY", "SECRET", "TOKEN"];
const NORMALIZED_ENVIRONMENT: [(&str, &str); 10] = [
    ("NO_COLOR", "1"),
    ("TERM", "dumb"),
    ("LANG", "C.UTF-8"),
    ("LC_CTYPE", "C.UTF-8"),
    ("LC_ALL", "C.UTF-8"),
    ("COLORTERM", ""),
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("GH_PAGER", "cat"),
    ("CODEX_CI", "1"),
];
#[cfg(unix)]
const SESSION_DEFAULT_SIGNALS: [libc::c_int; 6] = [
    libc::SIGCHLD,
    libc::SIGHUP,
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGTERM,
    libc::SIGALRM,
];

pub(super) struct SpawnedProcess {
    pub(super) child: ProcessChild,
    pub(super) stdin: Option<ProcessStdin>,
    pub(super) output: ProcessOutput,
    pub(super) process_group: SharedProcessGroup,
}

pub(super) struct ProcessChild {
    reaping: Reaping,
    process_group: SharedProcessGroup,
    exited: Arc<Exit>,
    group: Option<u32>,
}

#[derive(Default)]
pub(super) struct Exit {
    done: AtomicBool,
    ended: nanocode_sync::Notify,
    waiters: OnceLock<Arc<nanocode_sync::Notify>>,
}

impl Exit {
    fn mark(&self) {
        self.done.store(true, Ordering::SeqCst);
        self.ended.notify_waiters();
        if let Some(waiters) = self.waiters.get() {
            waiters.notify_waiters();
        }
    }

    pub(super) fn get(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }

    pub(super) async fn wait(&self) {
        let mut ended = std::pin::pin!(self.ended.notified());
        ended.as_mut().enable();
        if !self.get() {
            ended.await;
        }
    }

    pub(super) fn notify(&self, waiters: &Arc<nanocode_sync::Notify>) {
        let _ = self.waiters.set(Arc::clone(waiters));
    }
}

#[derive(Clone, Copy)]
pub(super) struct Completion {
    code: i32,
    killed: bool,
}

impl Completion {
    pub(super) fn piped(status: ExitStatus) -> Self {
        #[cfg(unix)]
        let killed = status.signal() == Some(libc::SIGKILL);
        #[cfg(not(unix))]
        let killed = false;
        Self {
            code: exit_code(status),
            killed,
        }
    }

    pub(super) const fn killed(self) -> bool {
        self.killed
    }
}

enum Reaping {
    Waiting(JoinHandle<io::Result<Completion>>),
    Reaped(io::Result<Completion>),
}

impl ProcessChild {
    pub(super) fn new(
        mut try_wait: impl FnMut() -> io::Result<Option<Completion>> + Send + 'static,
        pid: u32,
        io_driver_available: bool,
    ) -> Self {
        #[cfg(not(unix))]
        let _ = io_driver_available;
        let (commands, mut received) = mpsc::unbounded_channel::<GroupCommand>();
        let mut guard = ProcessGroupGuard::new(pid);
        let exited = Arc::new(Exit::default());
        let reaped = Arc::clone(&exited);
        let wait = nanocode_platform::spawn_task(async move {
            let mut listening = true;
            #[cfg(unix)]
            let mut sig = io_driver_available
                .then(|| {
                    nanocode_executor::signal::unix::signal(
                        nanocode_executor::signal::unix::SignalKind::child(),
                    )
                    .inspect_err(|error| {
                        nanocode_trace::warn!(%error, "shell exit notifications unavailable; using polling");
                    })
                    .ok()
                })
                .flatten();
            loop {
                while let Ok(cmd) = received.try_recv() {
                    cmd.apply(&mut guard);
                }
                match try_wait() {
                    Ok(None) => {}
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Ok(Some(status)) => {
                        guard.disarm();
                        reaped.mark();
                        return Ok(status);
                    }
                    Err(e) => {
                        guard.disarm();
                        reaped.mark();
                        return Err(e);
                    }
                }
                let exit = async {
                    #[cfg(unix)]
                    if let Some(signal) = sig.as_mut() {
                        return signal.recv().await.is_some();
                    }
                    nanocode_platform::sleep(REAP_POLL_INTERVAL).await;
                    true
                };
                nanocode_sync::select! {
                    command = received.recv(), if listening => match command {
                        Some(command) => command.apply(&mut guard),
                        None => listening = false,
                    },
                    notified = exit => {
                        #[cfg(unix)]
                        if !notified {
                            sig = None;
                        }
                        #[cfg(not(unix))]
                        let _ = notified;
                    }
                }
            }
        });
        Self {
            reaping: Reaping::Waiting(wait),
            process_group: SharedProcessGroup(commands),
            exited,
            group: Some(pid),
        }
    }

    #[cfg(unix)]
    pub(super) fn served(
        mut guard: ProcessGroupGuard,
        mut exit: oneshot::Receiver<io::Result<i32>>,
    ) -> Self {
        let (commands, mut received) = mpsc::unbounded_channel::<GroupCommand>();
        let exited = Arc::new(Exit::default());
        let reaped = Arc::clone(&exited);
        let wait = nanocode_platform::spawn_task(async move {
            let mut listening = true;
            let result = loop {
                nanocode_sync::select! {
                    command = received.recv(), if listening => match command {
                        Some(command) => command.apply(&mut guard),
                        None => listening = false,
                    },
                    status = &mut exit => {
                        let status = status.unwrap_or_else(|_| Err(io::Error::other("the shell server stopped")));
                        if status.is_ok() {
                            guard.disarm();
                        }
                        break status;
                    }
                }
            };
            reaped.mark();
            result.map(|code| Completion {
                code,
                killed: false,
            })
        });
        Self {
            reaping: Reaping::Waiting(wait),
            process_group: SharedProcessGroup(commands),
            exited,
            group: None,
        }
    }

    pub(super) const fn group(&self) -> Option<u32> {
        self.group
    }

    #[cfg(unix)]
    pub(super) fn process_group(&self) -> SharedProcessGroup {
        self.process_group.clone()
    }

    pub(super) fn exited(&self) -> Arc<Exit> {
        Arc::clone(&self.exited)
    }

    pub(super) async fn wait(&mut self) -> io::Result<i32> {
        self.completion().await.map(|s| s.code)
    }

    pub(super) async fn completion(&mut self) -> io::Result<Completion> {
        let copy = |r: &io::Result<Completion>| match r {
            Ok(s) => Ok(*s),
            Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
        };
        let result = match &mut self.reaping {
            Reaping::Reaped(r) => return copy(r),
            Reaping::Waiting(wait) => wait
                .await
                .map_err(|e| io::Error::other(format!("shell wait task failed: {e}")))
                .and_then(|r| r),
        };
        let reply = copy(&result);
        self.reaping = Reaping::Reaped(result);
        reply
    }
}

impl Drop for ProcessChild {
    fn drop(&mut self) {
        self.process_group.terminate_and_disarm();
    }
}

type Reply<T> = oneshot::Sender<io::Result<T>>;

enum GroupCommand {
    Interrupt(Reply<()>),
    Terminate(Option<Reply<bool>>),
}

impl GroupCommand {
    fn apply(self, guard: &mut ProcessGroupGuard) {
        match self {
            Self::Interrupt(reply) => drop(reply.send(guard.interrupt())),
            Self::Terminate(reply) => {
                let result = guard.signal_and_disarm();
                if let Some(reply) = reply {
                    drop(reply.send(result));
                }
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct SharedProcessGroup(mpsc::UnboundedSender<GroupCommand>);

impl SharedProcessGroup {
    async fn request<T>(
        &self,
        command: impl FnOnce(Reply<T>) -> GroupCommand,
        unavailable: T,
    ) -> io::Result<T> {
        let (reply, response) = oneshot::channel();
        if self.0.send(command(reply)).is_err() {
            return Ok(unavailable);
        }
        response.await.unwrap_or(Ok(unavailable))
    }

    pub(super) async fn interrupt(&self) -> io::Result<()> {
        self.request(GroupCommand::Interrupt, ()).await
    }

    pub(super) async fn terminate(&self) -> io::Result<bool> {
        self.request(|reply| GroupCommand::Terminate(Some(reply)), false)
            .await
    }

    pub(super) fn terminate_and_disarm(&self) {
        let _ = self.0.send(GroupCommand::Terminate(None));
    }
}

type PtyWrite = (Vec<u8>, oneshot::Sender<io::Result<()>>);

pub(super) struct ProcessStdin(mpsc::UnboundedSender<PtyWrite>);

impl ProcessStdin {
    #[cfg(unix)]
    fn pty(terminal: std::os::fd::OwnedFd) -> Self {
        let mut writer = std::fs::File::from(terminal);
        let (sender, mut writes) = mpsc::unbounded_channel::<PtyWrite>();
        drop(nanocode_platform::spawn_blocking(move || {
            while let Some((bytes, reply)) = writes.blocking_recv() {
                drop(reply.send(writer.write_all(&bytes).and_then(|()| writer.flush())));
            }
            if let Ok(settings) = nanocode_sys::unix::terminal_attributes(&writer) {
                let end = settings.end_of_file();
                if end != 0 {
                    drop(writer.write_all(&[b'\n', end]));
                }
            }
        }));
        Self(sender)
    }

    pub(super) async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let stopped = || io::Error::new(io::ErrorKind::BrokenPipe, "PTY writer stopped");
        let (reply, written) = oneshot::channel();
        self.0
            .send((bytes.to_vec(), reply))
            .map_err(|_| stopped())?;
        written.await.map_err(|_| stopped())?
    }
}

pub(super) enum ProcessOutput {
    Pipes {
        stdout: Option<ChildStdout>,
        stderr: Option<ChildStderr>,
    },
    Pty(std::fs::File),
    #[cfg(unix)]
    Streams {
        stdout: super::embedded::Reader,
        stderr: super::embedded::Reader,
    },
    #[cfg(unix)]
    Stream(super::embedded::Reader),
}

pub(super) trait Ready {
    fn ready(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>>;
    fn open(&self) -> Open;
}

#[cfg(unix)]
fn ready(pipe: impl std::os::fd::AsFd, buffer: &mut [u8]) -> io::Result<Option<usize>> {
    loop {
        match nanocode_sys::unix::read(&pipe, &mut *buffer) {
            Ok(read) => return Ok(Some(read)),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

#[cfg(not(unix))]
fn ready<P>(_: P, _: &mut [u8]) -> io::Result<Option<usize>> {
    Err(io::ErrorKind::Unsupported.into())
}

impl Ready for ChildStdout {
    fn ready(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>> {
        ready(&*self, buffer)
    }
    fn open(&self) -> Open {
        Open::new(self)
    }
}

impl Ready for ChildStderr {
    fn ready(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>> {
        ready(&*self, buffer)
    }
    fn open(&self) -> Open {
        Open::new(self)
    }
}

pub(super) fn with_default_shell(environment: &mut Vec<(OsString, OsString)>) {
    let bash = OsString::from(selection::default_shell_path());
    if !environment.iter().any(|(name, _)| name == "SHELL") {
        environment.push((OsString::from("SHELL"), bash.clone()));
    }
    environment.push((OsString::from("PSH_NAME"), bash));
}

#[cfg(unix)]
pub(super) async fn spawn_fast(
    script: &str,
    workdir: &Path,
    shell: &Shell,
    login: bool,
    environment: &[(OsString, OsString)],
    streams: super::embedded::Streams,
) -> Option<SpawnedProcess> {
    match super::embedded::spawn(script, workdir, environment, login, streams) {
        Some(spawned) => Some(spawned),
        None => super::warm::spawn(script, workdir, shell, login, environment).await,
    }
}

pub(super) fn spawn(
    script: &str,
    workspace: &Path,
    shell: &Shell,
    login: bool,
    tty: bool,
    environment: &[(OsString, OsString)],
) -> io::Result<SpawnedProcess> {
    if tty {
        #[cfg(unix)]
        return spawn_pty(script, workspace, shell, login, environment);
        #[cfg(not(unix))]
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a terminal session (tty) needs a Unix host",
        ));
    }
    let mut command = Command::new(shell.path());
    command
        .args(shell.args(script, login))
        .current_dir(workspace)
        .env_clear()
        .envs(environment.iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command.spawn()?;
    let pid = child
        .id()
        .ok_or_else(|| io::Error::other("spawned shell without a process identifier"))?;
    let output = ProcessOutput::Pipes {
        stdout: child.stdout.take(),
        stderr: child.stderr.take(),
    };
    let child = ProcessChild::new(
        move || child.try_wait().map(|s| s.map(Completion::piped)),
        pid,
        true,
    );
    Ok(SpawnedProcess {
        stdin: None,
        output,
        process_group: child.process_group.clone(),
        child,
    })
}

#[cfg(unix)]
fn spawn_pty(
    script: &str,
    workspace: &Path,
    shell: &Shell,
    login: bool,
    environment: &[(OsString, OsString)],
) -> io::Result<SpawnedProcess> {
    let (controller, terminal) = nanocode_sys::unix::open_pseudoterminal()?;
    nanocode_sys::unix::set_window_size(
        &terminal,
        nanocode_sys::unix::WindowSize {
            rows: 24,
            columns: 80,
        },
    )?;
    let mut command = std::process::Command::new(shell.path());
    command
        .args(shell.args(script, login))
        .current_dir(workspace)
        .env_clear()
        .envs(environment.iter().cloned())
        .stdin(Stdio::from(terminal.try_clone()?))
        .stdout(Stdio::from(terminal.try_clone()?))
        .stderr(Stdio::from(terminal));
    nanocode_sys::unix::lead_session(&mut command, &SESSION_DEFAULT_SIGNALS);
    let mut child = command.spawn()?;
    drop(command);
    let pid = child.id();
    let reader = std::fs::File::from(controller.try_clone()?);
    let child = ProcessChild::new(
        move || child.try_wait().map(|s| s.map(Completion::piped)),
        pid,
        false,
    );
    Ok(SpawnedProcess {
        process_group: child.process_group.clone(),
        child,
        stdin: Some(ProcessStdin::pty(controller)),
        output: ProcessOutput::Pty(reader),
    })
}

fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = status.signal() {
        return status
            .code()
            .unwrap_or_else(|| 128_i32.saturating_add(signal));
    }
    status.code().unwrap_or(1)
}

enum Guarded {
    #[cfg(unix)]
    Group(i32),
    #[cfg(not(unix))]
    Group(u32),
    #[cfg(unix)]
    Running(Arc<dyn crate::embedded::Running>),
}

pub struct ProcessGroupGuard {
    guarded: Option<Guarded>,
}

impl ProcessGroupGuard {
    pub fn new(pid: u32) -> Self {
        #[cfg(unix)]
        let guarded = i32::try_from(pid).ok().map(Guarded::Group);
        #[cfg(not(unix))]
        let guarded = Some(Guarded::Group(pid));
        Self { guarded }
    }

    #[cfg(unix)]
    pub(super) fn embedded(running: Arc<dyn crate::embedded::Running>) -> Self {
        Self {
            guarded: Some(Guarded::Running(running)),
        }
    }

    #[cfg(unix)]
    pub(super) fn interrupt(&self) -> io::Result<()> {
        match &self.guarded {
            None => Ok(()),
            Some(Guarded::Group(pg)) => {
                match nanocode_platform::unix::signal_group(*pg, libc::SIGINT) {
                    Err(e) if e.raw_os_error() != Some(libc::ESRCH) => Err(e),
                    _ => Ok(()),
                }
            }
            Some(Guarded::Running(running)) => {
                running.interrupt();
                Ok(())
            }
        }
    }

    #[cfg(not(unix))]
    pub(super) fn interrupt(&self) -> io::Result<()> {
        self.terminate().map(drop)
    }

    #[cfg(unix)]
    fn terminate(&self) -> io::Result<bool> {
        let pg = match &self.guarded {
            None => return Ok(false),
            Some(Guarded::Group(pg)) => *pg,
            Some(Guarded::Running(running)) => {
                running.stop();
                return Ok(false);
            }
        };
        for signal in [libc::SIGSTOP, libc::SIGKILL] {
            match nanocode_platform::unix::signal_group(pg, signal) {
                Ok(()) => {}
                Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Ok(false),
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    #[cfg(windows)]
    fn terminate(&self) -> io::Result<bool> {
        let Some(Guarded::Group(pg)) = &self.guarded else {
            return Ok(false);
        };
        std::process::Command::new("taskkill.exe")
            .args(["/PID", &pg.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|_| false)
    }

    #[cfg(not(any(unix, windows)))]
    fn terminate(&self) -> io::Result<bool> {
        Ok(false)
    }

    pub(super) fn disarm(&mut self) {
        self.guarded = None;
    }

    pub fn terminate_and_disarm(&mut self) -> io::Result<()> {
        self.signal_and_disarm().map(drop)
    }

    fn signal_and_disarm(&mut self) -> io::Result<bool> {
        let result = self.terminate();
        self.disarm();
        result
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}

pub(super) fn sanitized_environment(
    overrides: &[(OsString, OsString)],
    secret_overrides: &[(OsString, OsString)],
) -> (Vec<(OsString, OsString)>, Redactor) {
    let mut environment = Vec::new();
    let mut redactor = Redactor::raw(MIN_REDACTED_SECRET_BYTES);
    let set = |env: &mut Vec<(OsString, OsString)>, name: OsString, value: OsString| {
        env.retain(|(c, _)| c != &name);
        env.push((name, value));
    };
    let redact_if_long = |r: &mut Redactor, value: &OsStr| {
        if let Some(v) = value.to_str().filter(|v| v.len() >= 8) {
            r.add(v, REDACTED);
        }
    };
    for (name, value) in secret_overrides {
        if let Some(value) = value.to_str() {
            redactor.add(value, &format!("[secret {}]", name.to_string_lossy()));
        }
    }
    for (name, value) in env::vars_os() {
        if crate::SessionEnvironment::controls(&name) {
            continue;
        }
        if is_sensitive_name(&name) {
            redact_if_long(&mut redactor, &value);
        } else {
            environment.push((name, value));
        }
    }
    for (name, value) in NORMALIZED_ENVIRONMENT {
        set(&mut environment, name.into(), value.into());
    }
    for (name, value) in crate::command_environment().iter().chain(overrides) {
        set(&mut environment, name.clone(), value.clone());
        if is_sensitive_name(name) {
            redact_if_long(&mut redactor, value);
        }
    }
    for (name, value) in secret_overrides {
        set(&mut environment, name.clone(), value.clone());
    }
    (environment, redactor)
}

#[must_use]
pub fn ambient_sensitive_environment() -> Vec<(OsString, OsString)> {
    env::vars_os()
        .filter(|(name, _)| is_sensitive_name(name))
        .collect()
}

fn is_sensitive_name(name: &OsStr) -> bool {
    name.as_encoded_bytes().split(|&b| b == b'_').any(|part| {
        SENSITIVE_ENV_PARTS
            .iter()
            .any(|s| part.eq_ignore_ascii_case(s.as_bytes()))
    })
}

#[derive(Clone)]
pub(super) struct OutputCapture {
    owner: Actor<super::CapturedOutput>,
    limit: usize,
}

impl OutputCapture {
    pub(super) fn new(limit: usize, take_limit: usize) -> io::Result<Self> {
        Ok(Self {
            owner: Actor::spawn(super::CapturedOutput::new(take_limit))?,
            limit,
        })
    }

    pub(super) async fn push(&self, bytes: Vec<u8>) -> Result<(), Stopped> {
        let limit = self.limit;
        self.owner
            .run(move |captured| Box::pin(async move { captured.push(&bytes, limit) }))
            .await
    }

    pub(super) async fn take(&self) -> Result<super::CapturedChunk, Stopped> {
        self.owner
            .run(|captured| Box::pin(async move { captured.take() }))
            .await
    }
}

#[cfg(unix)]
static OPEN: std::sync::LazyLock<nanocode_sync::Atom<Vec<Arc<std::os::fd::OwnedFd>>>> =
    std::sync::LazyLock::new(nanocode_sync::Atom::default);

pub(super) struct Open(#[cfg(unix)] Option<Arc<std::os::fd::OwnedFd>>);

impl Open {
    #[cfg(unix)]
    pub(super) fn new(pipe: &impl std::os::fd::AsFd) -> Self {
        let output = pipe.as_fd().try_clone_to_owned().ok().map(Arc::new);
        if let Some(output) = &output {
            OPEN.update(|open| open.push(Arc::clone(output)));
        }
        Self(output)
    }

    #[cfg(not(unix))]
    pub(super) const fn new<P>(_: &P) -> Self {
        Self()
    }

    pub(super) const fn none() -> Self {
        Self(
            #[cfg(unix)]
            None,
        )
    }
}

#[cfg(unix)]
impl Drop for Open {
    fn drop(&mut self) {
        if let Some(output) = self.0.take() {
            OPEN.update(|open| open.retain(|other| !Arc::ptr_eq(other, &output)));
        }
    }
}

#[cfg(unix)]
pub(super) fn open_outputs() -> Vec<Arc<std::os::fd::OwnedFd>> {
    OPEN.read(Vec::clone)
}

pub(super) async fn discard(mut pipe: impl AsyncRead + Unpin, _open: Open) {
    let _ = nanocode_io::copy(&mut pipe, &mut nanocode_io::sink()).await;
}

pub(super) fn spawn_drain<P: AsyncRead + Ready + Unpin + Send + 'static>(
    pipe: Option<P>,
    chunks: &OutputCapture,
    activity: &Arc<LastActivity>,
    exited: &Arc<Exit>,
) -> JoinHandle<()> {
    nanocode_platform::spawn_task(drain(
        pipe,
        chunks.clone(),
        Arc::clone(activity),
        Arc::clone(exited),
    ))
}

async fn drain<P: AsyncRead + Ready + Unpin + Send + 'static>(
    mut pipe: Option<P>,
    chunks: OutputCapture,
    activity: Arc<LastActivity>,
    exited: Arc<Exit>,
) {
    let Some(mut pipe) = pipe.take() else {
        return;
    };
    let open = pipe.open();
    let mut buffer = [0_u8; READ_BUFFER_LENGTH];
    loop {
        let read = nanocode_sync::select! {
            () = exited.wait() => break,
            read = pipe.read(&mut buffer) => read,
        };
        match read {
            Ok(0) => return,
            Ok(n) => {
                activity.touch();
                if chunks.push(buffer[..n].to_vec()).await.is_err() {
                    return;
                }
            }
            Err(error) => {
                let _ = chunks
                    .push(format!("failed to read command output: {error}").into_bytes())
                    .await;
                return;
            }
        }
    }
    loop {
        match pipe.ready(&mut buffer) {
            Ok(Some(0)) | Err(_) => return,
            Ok(Some(n)) => {
                activity.touch();
                if chunks.push(buffer[..n].to_vec()).await.is_err() {
                    return;
                }
            }
            Ok(None) => {
                drop(nanocode_platform::spawn_task(discard(pipe, open)));
                return;
            }
        }
    }
}

pub(super) fn drain_blocking(
    mut pipe: std::fs::File,
    chunks: OutputCapture,
    activity: Arc<LastActivity>,
) -> JoinHandle<()> {
    nanocode_platform::spawn_blocking(move || {
        let _open = Open::new(&pipe);
        let mut buffer = [0_u8; READ_BUFFER_LENGTH];
        loop {
            match pipe.read(&mut buffer) {
                Ok(0) => return,
                Ok(n) => {
                    activity.touch();
                    if nanocode_sync::block_on(chunks.push(buffer[..n].to_vec())).is_err() {
                        return;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    })
}
