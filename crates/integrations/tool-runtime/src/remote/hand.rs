use super::{
    ExecutorOptions, HandActivity, HandCapabilities,
    native::{
        Dial, DialStages, Role, Served, SocketPolicy, dial_staged, error, hand_core,
        request_headers, serve, serve_tracked_stream, serving, validate_policy,
    },
    pricing::{HandPricing, Meter, Priced},
};
use crate::embedded::{CodeModeHostError, HostFuture};
use nanocode_code_mode::remote::{
    HandCore, HandEnvironment, HandHostInfo, HostInfoLimits, HostInfoSource,
};
use nanocode_executor::TcpListener;
use nanocode_sync::{future::BoxFuture, mpsc};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
const MAX_NAME_BYTES: usize = 48;
const POLICY_CLOSE: u16 = 1008;
const RESTART_CLOSE: u16 = 1012;
const FRESH_CONNECTION: Duration = Duration::from_secs(10);
#[derive(Clone, Debug)]
pub enum HandEndpoint {
    Connect(String),
    Listen(SocketAddr),
}
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum HandEvent {
    Connecting {
        endpoint: String,
    },
    Connected {
        endpoint: String,
        dialed: DialStages,
    },
    Moving {
        endpoint: String,
    },
    Listening {
        endpoint: String,
    },
    BrainConnected {
        peer: SocketAddr,
    },
    Disconnected {
        reason: String,
    },
    Retrying {
        delay: Duration,
    },
    Revoked,
    Replaced,
    Rejected {
        status: u16,
    },
    Unconfirmed {
        status: u16,
        retry: Duration,
    },
}
pub type ConfirmRefusal = Arc<dyn Fn(u16) -> BoxFuture<'static, bool> + Send + Sync>;
pub struct Hand {
    endpoint: HandEndpoint,
    token: String,
    name: Option<String>,
    headers: Vec<(String, String)>,
    directory: Option<PathBuf>,
    tools: crate::Tools,
    policy: SocketPolicy,
    activity: HandActivity,
    callback_hold: Option<Duration>,
    device: Option<Arc<dyn HandCapabilities>>,
    tools_only: bool,
    environment: Option<HandEnvironment>,
    host_info: Option<HostInfoSource>,
    host_info_limits: HostInfoLimits,
    pricing: Option<HandPricing>,
    confirm: Option<(ConfirmRefusal, Duration)>,
    runtime: Option<String>,
    version: Option<String>,
}
impl Hand {
    pub fn connect(url: impl Into<String>, token: impl Into<String>, tools: crate::Tools) -> Self {
        Self::new(HandEndpoint::Connect(url.into()), token.into(), tools)
    }
    pub fn listen(address: SocketAddr, token: impl Into<String>, tools: crate::Tools) -> Self {
        Self::new(HandEndpoint::Listen(address), token.into(), tools)
    }
    fn new(endpoint: HandEndpoint, token: String, tools: crate::Tools) -> Self {
        Self {
            endpoint,
            token,
            name: None,
            headers: Vec::new(),
            directory: None,
            activity: serving(&tools),
            tools,
            policy: SocketPolicy::runner(),
            callback_hold: None,
            device: None,
            tools_only: false,
            environment: None,
            host_info: None,
            host_info_limits: HostInfoLimits::default(),
            pricing: None,
            confirm: None,
            runtime: None,
            version: None,
        }
    }
    #[must_use]
    pub fn resume_runtime(mut self, runtime: impl Into<String>) -> Self {
        self.runtime = Some(runtime.into());
        self
    }
    #[must_use]
    pub fn confirm_refusals(mut self, confirm: ConfirmRefusal, retry: Duration) -> Self {
        self.confirm = Some((confirm, retry));
        self
    }
    #[must_use]
    pub fn pricing(mut self, pricing: HandPricing) -> Self {
        self.pricing = Some(pricing);
        self
    }
    #[must_use]
    pub fn capabilities(mut self, device: Arc<dyn HandCapabilities>) -> Self {
        self.device = Some(device);
        self
    }
    #[must_use]
    pub const fn tools_only(mut self) -> Self {
        self.tools_only = true;
        self
    }
    #[must_use]
    pub fn environment(mut self, env: HandEnvironment) -> Self {
        self.environment = Some(env);
        self
    }
    #[must_use]
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }
    #[must_use]
    pub fn host_info(self, info: HandHostInfo) -> Self {
        self.host_info_source(Arc::new(move || {
            let i = info.clone();
            Box::pin(async move { i })
        }))
    }
    #[must_use]
    pub fn host_info_source(mut self, source: HostInfoSource) -> Self {
        self.host_info = Some(source);
        self
    }
    #[must_use]
    pub const fn host_info_limits(mut self, limits: HostInfoLimits) -> Self {
        self.host_info_limits = limits;
        self
    }
    #[must_use]
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
    #[must_use]
    pub fn directory(mut self, dir: impl Into<PathBuf>) -> Self {
        self.directory = Some(dir.into());
        self
    }
    #[must_use]
    pub const fn callback_hold(mut self, hold: Duration) -> Self {
        self.callback_hold = Some(hold);
        self
    }
    #[must_use]
    pub const fn policy(mut self, policy: SocketPolicy) -> Self {
        self.policy = policy;
        self
    }
    #[must_use]
    pub fn activity(&self) -> HandActivity {
        self.activity.clone()
    }
    pub fn machine_name() -> Result<String, CodeModeHostError> {
        let host = host_name()?;
        let mut name = String::new();
        for ch in host.trim().chars().flat_map(char::to_lowercase) {
            let next = if ch.is_ascii_alphanumeric() || ch == '-' {
                ch
            } else {
                '-'
            };
            if !(next == '-' && name.ends_with('-')) {
                name.push(next);
            }
        }
        let trimmed = name.trim_matches('-');
        let name = if trimmed.starts_with(|c: char| c.is_ascii_alphabetic()) {
            trimmed.to_owned()
        } else {
            format!("hand-{trimmed}")
        };
        let name = name
            .get(..MAX_NAME_BYTES)
            .unwrap_or(&name)
            .trim_end_matches('-')
            .to_owned();
        crate::attachment::RemoteRunner::new(&name).map_err(error)?;
        Ok(name)
    }
    pub fn run<F: FnMut(HandEvent) + Send + 'static>(
        self,
        mut events: F,
    ) -> BoxFuture<'static, Result<(), CodeModeHostError>> {
        Box::pin(async move {
            validate_policy(self.policy)?;
            let _ = nanocode_process::raise_open_file_limit();
            let dir = match self.directory {
                Some(d) => d,
                None => std::env::current_dir().map_err(error)?,
            };
            let dir = nanocode_executor::fs::canonicalize(&dir)
                .await
                .map_err(error)?;
            let name = match self.name {
                Some(n) => n,
                None => Self::machine_name()?,
            };
            crate::attachment::RemoteRunner::new(&name).map_err(error)?;
            let meter = self.pricing.clone().map(|p| Meter::new(p, &dir));
            let device = match &self.pricing {
                Some(p) => Some(Arc::new(Priced {
                    capability: p.capability(),
                    inner: self.device.clone(),
                }) as Arc<dyn HandCapabilities>),
                None => self.device.clone(),
            };
            let mut resumed = self.runtime.is_some();
            let mut options = ExecutorOptions {
                name: Some(name),
                runtime_id: Some(
                    self.runtime
                        .unwrap_or_else(|| nanocode_platform::uuid_v4().to_string()),
                ),
                callback_timeout: None,
                callback_hold: self.callback_hold,
                device,
                tools_only: self.tools_only,
                environment: self.environment.clone(),
                moves: false,
                version: self.version.clone(),
                host_info: self.host_info.clone().map(|src| {
                    let limits = self.host_info_limits;
                    Arc::new(move || {
                        let fut = src();
                        Box::pin(async move { fut.await.limited(limits) })
                            as HostFuture<'static, HandHostInfo>
                    }) as HostInfoSource
                }),
            };
            let policy = self.policy;
            match self.endpoint {
                HandEndpoint::Connect(endpoint) => {
                    let target = crate::attachment::AttachmentTarget::new(endpoint, self.token)
                        .map_err(error)?;
                    let headers = request_headers(&self.headers)?;
                    let mut backoff = crate::attachment::INITIAL_TRANSPORT_BACKOFF;
                    options.moves = true;
                    let renew = |opts: &ExecutorOptions| {
                        hand_core(
                            dir.clone(),
                            self.tools.clone(),
                            opts.clone(),
                            self.activity.clone(),
                        )
                    };
                    let mut core = renew(&options);
                    let mut leaving: Option<Serving> = None;
                    loop {
                        let ep = target.endpoint().to_string();
                        events(if leaving.is_some() {
                            HandEvent::Moving {
                                endpoint: ep.clone(),
                            }
                        } else {
                            HandEvent::Connecting {
                                endpoint: ep.clone(),
                            }
                        });
                        let mut offered = headers.clone();
                        if let Ok(d) = core.catalog_digest().await
                            && let Ok(v) = nanocode_http::types::HeaderValue::from_str(&d)
                        {
                            offered.insert(super::CATALOG_HEADER, v);
                        }
                        let mut dialing = std::pin::pin!(dial_staged(&target, &offered, policy));
                        let dialed = loop {
                            nanocode_sync::select! {
                                d = &mut dialing => break d,
                                served = left(&mut leaving) => {
                                    leaving = None;
                                    if matches!(settle(served, true, &mut core, &mut options, &renew, &mut events).await, Next::Stop) { return Ok(()); }
                                }
                            }
                        };
                        let mut fresh = false;
                        match dialed {
                            Ok((socket, dialed, held, zstd)) => {
                                let started = Instant::now();
                                let role = if leaving.is_some() {
                                    Role::Standby
                                } else {
                                    Role::Current
                                };
                                let mut link = Serving::spawn(
                                    socket,
                                    &core,
                                    policy,
                                    meter.clone(),
                                    role,
                                    held,
                                    zstd,
                                );
                                let ended = loop {
                                    nanocode_sync::select! {
                                        s = ended(&mut link.task) => break Phase::Ended(s),
                                        Some(note) = link.notes.recv() => match note {
                                            Note::Heard => events(HandEvent::Connected { endpoint: ep.clone(), dialed }),
                                            Note::Moved => break Phase::Moved,
                                        },
                                        s = left(&mut leaving) => {
                                            leaving = None;
                                            match settle(s, true, &mut core, &mut options, &renew, &mut events).await {
                                                Next::Stop => return Ok(()),
                                                Next::Redial { fenced: true } => break Phase::Fenced,
                                                Next::Redial { fenced: false } => {}
                                            }
                                        }
                                    }
                                };
                                let served = match ended {
                                    Phase::Ended(s) => s,
                                    Phase::Moved => {
                                        leaving = Some(link);
                                        continue;
                                    }
                                    Phase::Fenced => {
                                        drop(link);
                                        backoff = crate::attachment::MAX_TRANSPORT_BACKOFF;
                                        let delay =
                                            crate::attachment::reconnect_delay(&mut backoff);
                                        events(HandEvent::Retrying { delay });
                                        nanocode_platform::sleep(delay).await;
                                        continue;
                                    }
                                };
                                drop(link);
                                if std::mem::take(&mut resumed)
                                    && served
                                        .result
                                        .as_ref()
                                        .is_err_and(|e| e.message() == super::HAND_REPLACED)
                                {
                                    reset_runtime(&mut core, &mut options, &renew).await;
                                    events(HandEvent::Disconnected {
                                        reason: "the brain retired the resumed runtime; reconnecting as a new runtime".into(),
                                    });
                                    continue;
                                }
                                fresh = (served.heard && served.close_code == Some(RESTART_CLOSE))
                                    || started.elapsed() >= FRESH_CONNECTION;
                                if fresh {
                                    backoff = crate::attachment::INITIAL_TRANSPORT_BACKOFF;
                                }
                                match settle(
                                    served,
                                    false,
                                    &mut core,
                                    &mut options,
                                    &renew,
                                    &mut events,
                                )
                                .await
                                {
                                    Next::Stop => return Ok(()),
                                    Next::Redial { fenced: true } => {
                                        leaving = None;
                                        fresh = false;
                                        backoff = crate::attachment::MAX_TRANSPORT_BACKOFF;
                                    }
                                    Next::Redial { fenced: false } => {}
                                }
                            }
                            Err(Dial::Rejected(issue, status)) => {
                                drop(leaving.take());
                                core.reset().await;
                                if let (Some(status @ (401 | 403)), Some((confirm, retry))) =
                                    (status, &self.confirm)
                                    && !confirm(status).await
                                {
                                    options.runtime_id =
                                        Some(nanocode_platform::uuid_v4().to_string());
                                    core = renew(&options);
                                    events(HandEvent::Unconfirmed {
                                        status,
                                        retry: *retry,
                                    });
                                    nanocode_platform::sleep(*retry).await;
                                    continue;
                                }
                                if let Some(status) = status {
                                    events(HandEvent::Rejected { status });
                                }
                                return Err(issue);
                            }
                            Err(Dial::Failed(issue)) => events(HandEvent::Disconnected {
                                reason: issue.to_string(),
                            }),
                        }
                        let delay = if fresh {
                            Duration::ZERO
                        } else {
                            crate::attachment::reconnect_delay(&mut backoff)
                        };
                        events(HandEvent::Retrying { delay });
                        if !delay.is_zero() {
                            nanocode_platform::sleep(delay).await;
                        }
                    }
                }
                HandEndpoint::Listen(address) => {
                    if !address.ip().is_loopback() {
                        return Err(error(
                            "plaintext hand listeners require a loopback address; use a TLS proxy for remote access",
                        ));
                    }
                    let listener = TcpListener::bind(address).await.map_err(error)?;
                    events(HandEvent::Listening {
                        endpoint: format!("ws://{}/", listener.local_addr().map_err(error)?),
                    });
                    let mut conns = nanocode_executor::JoinSet::new();
                    let (report, mut reports) = mpsc::unbounded_channel();
                    loop {
                        nanocode_sync::select! {
                            Some(ev) = reports.recv() => events(ev),
                            Some(done) = conns.join_next(), if !conns.is_empty() => if let Err(e) = done {
                                events(HandEvent::Disconnected { reason: e.to_string() });
                            },
                            accepted = listener.accept() => match accepted {
                                Ok((stream, peer)) => {
                                    nanocode_trace::debug!(target: "nanocode_code_mode::attachment", %peer, "hand listener accepted a TCP connection");
                                    let (token, dir, tools, opts, act, meter, rep) = (
                                        self.token.clone(), dir.clone(), self.tools.clone(), options.clone(),
                                        self.activity.clone(), meter.clone(), report.clone(),
                                    );
                                    nanocode_platform::spawn_joined(&mut conns, async move {
                                        let res = serve_tracked_stream(stream, &token, &dir, tools, policy, opts, act, meter, || {
                                            let _ = rep.send(HandEvent::BrainConnected { peer });
                                        }).await;
                                        let reason = match res {
                                            Ok(()) => format!("the brain at {peer} closed the connection"),
                                            Err(e) => format!("{peer}: {e}"),
                                        };
                                        let _ = rep.send(HandEvent::Disconnected { reason });
                                    });
                                }
                                Err(e) => events(HandEvent::Disconnected { reason: e.to_string() }),
                            },
                        }
                    }
                }
            }
        })
    }
}
async fn reset_runtime(
    core: &mut HandCore,
    options: &mut ExecutorOptions,
    renew: &impl Fn(&ExecutorOptions) -> HandCore,
) {
    core.reset().await;
    options.runtime_id = Some(nanocode_platform::uuid_v4().to_string());
    *core = renew(options);
}
struct Serving {
    task: nanocode_executor::JoinHandle<Served>,
    notes: mpsc::UnboundedReceiver<Note>,
}
enum Note {
    Heard,
    Moved,
}
impl Serving {
    fn spawn(
        socket: super::native::DialedSocket,
        core: &HandCore,
        policy: SocketPolicy,
        meter: Option<Arc<Meter>>,
        role: Role,
        held: Option<String>,
        zstd: bool,
    ) -> Self {
        let (tx, notes) = mpsc::unbounded_channel();
        let core = core.clone();
        let task = nanocode_platform::spawn_task(async move {
            let moved = tx.clone();
            serve(
                socket,
                &core,
                policy,
                meter,
                role,
                held,
                zstd,
                move || drop(tx.send(Note::Heard)),
                move || drop(moved.send(Note::Moved)),
            )
            .await
        });
        Self { task, notes }
    }
}
impl Drop for Serving {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn ended(task: &mut nanocode_executor::JoinHandle<Served>) -> Served {
    task.await.unwrap_or_else(|e| Served {
        result: Err(error(e)),
        close_code: None,
        heard: false,
    })
}
async fn left(leaving: &mut Option<Serving>) -> Served {
    match leaving {
        Some(s) => ended(&mut s.task).await,
        None => std::future::pending().await,
    }
}
enum Phase {
    Ended(Served),
    Moved,
    Fenced,
}
enum Next {
    Stop,
    Redial { fenced: bool },
}
async fn settle<F: FnMut(HandEvent)>(
    served: Served,
    is_left: bool,
    core: &mut HandCore,
    options: &mut ExecutorOptions,
    renew: &impl Fn(&ExecutorOptions) -> HandCore,
    events: &mut F,
) -> Next {
    match served.result {
        Err(e) if e.message() == nanocode_tool_host::attachment::ATTACHMENT_REVOKED_REASON => {
            core.reset().await;
            events(HandEvent::Revoked);
            Next::Stop
        }
        Err(e) if e.message() == super::HAND_REPLACED => {
            core.reset().await;
            events(HandEvent::Replaced);
            Next::Stop
        }
        res if served.close_code == Some(POLICY_CLOSE) => {
            reset_runtime(core, options, renew).await;
            let reason = res
                .err()
                .map_or_else(|| "no reason".to_owned(), |e| e.message().to_owned());
            events(HandEvent::Disconnected {
                reason: format!(
                    "the brain fenced this runtime with a policy close (1008): {reason}; reconnecting as a new runtime"
                ),
            });
            Next::Redial { fenced: true }
        }
        _ if is_left => Next::Redial { fenced: false },
        Ok(()) => {
            events(HandEvent::Disconnected {
                reason: "the brain closed the connection".into(),
            });
            Next::Redial { fenced: false }
        }
        Err(e) => {
            events(HandEvent::Disconnected {
                reason: e.to_string(),
            });
            Next::Redial { fenced: false }
        }
    }
}
#[cfg(unix)]
fn host_name() -> Result<String, CodeModeHostError> {
    nanocode_platform::unix::host_name()
        .map_err(error)?
        .into_string()
        .map_err(|_| error("the host name is not valid UTF-8"))
}
#[cfg(windows)]
fn host_name() -> Result<String, CodeModeHostError> {
    std::env::var("COMPUTERNAME").map_err(error)
}
