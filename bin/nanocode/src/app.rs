use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    task::Poll,
    time::{Duration, Instant},
};

use nanocode::{
    AgentStatus, ExecutionPolicyDisposition, ExecutorSelection, ModelSelection, Nanocode,
    PromptRequest, PromptRoute, Runner, RunnerEvent, RunnerInfo, RunnerProtocol, RunnerServer,
    RunnerServerConfig, RunnerStatus, ScopedAgentUpdate, ServiceTier, Thinking, TurnControl,
    TurnResult,
    agent::{
        Agent, AgentEvents,
        events::{AgentEvent, AgentEventKind, SharedTextDelta, TextDeltaRef, TimedAgentEvent},
        input::Prompt,
    },
    code_mode::attachment::RemoteMode,
    durability::{SessionSummary, TranscriptItem},
};
use nanocode_observability::TUI_TARGET;
use nanocode_sync::{
    StreamExt,
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
};
use nanocode_tui::{
    composer::{Composer, ComposerAction, EditorMode},
    effort::{DialAction, EffortDial},
    history::History,
    input::{
        Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
        MouseEventKind,
    },
    picker::{Picker, PickerAction, PickerItem},
    queue::{Queue, QueueKind, QueueState, QueuedPrompt},
    scheduler::RenderScheduler,
    spinner::{LABEL_TICK, Spinner},
    terminal::{
        Blocker, ProgramResume, ProgramStatus, ProgramStatusRecord, SelectionEvent, TerminalSession,
    },
    theme::Theme,
    transcript::{CellKind, NoticeLevel, ToolStatus, Transcript, TranscriptPolicy},
    tree::{AgentTree, NodeStatus, TreeNode},
};
use serde::{Deserialize, Serialize};

use crate::{
    events::{Accepted, EventMapper},
    focus::Scope,
    host::{Host, Result, Route},
    models,
    side::SIDE_AGENT,
    view,
};

pub(crate) use crate::models::family_label;

pub const DISPLAY_FRAME: Duration = Duration::from_micros(8_333);
pub const SPINNER_FRAME: Duration = Duration::from_millis(80);
pub const QUIT_CONFIRMATION: Duration = Duration::from_secs(3);
pub const ESCAPE_INTERRUPT_WINDOW: Duration = Duration::from_secs(1);
pub const ESCAPE_CLEAR_WINDOW: Duration = Duration::from_millis(500);
pub const AUTOSCROLL_STEP: Duration = Duration::from_millis(50);
pub const TOOL_PREVIEW_LINES: usize = 6;
pub const DIFF_PREVIEW_LINES: usize = 40;
const PROGRAM_STATUS_APP: &str = "nanocode";
const OWNER_MOVED: &str = "this session was opened in another nc window, which now owns it; this window stopped writing so the two cannot conflict. /resume here takes it back and stops the other window";

pub static FIRST_FRAME: nanocode_sync::SetOnce<()> = nanocode_sync::SetOnce::const_new();

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Redraw {
    None,
    Streaming,
    Immediate,
}

pub(crate) fn new_transcript(quiet: bool) -> Transcript {
    let mut t = Transcript::new(TranscriptPolicy {
        collapsed_preview_lines: TOOL_PREVIEW_LINES,
        collapsed_diff_lines: DIFF_PREVIEW_LINES,
    });
    t.set_quiet(quiet);
    t
}

async fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use nanocode_io::AsyncWriteExt;
    let mut options = nanocode_executor::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path).await?;
    file.write_all(bytes).await?;
    file.sync_all().await?;
    Ok(())
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Listener {
    address: String,
    token: String,
    replace: bool,
    call_timeout: Option<Duration>,
}

impl Listener {
    fn of(server: &RunnerServer) -> Self {
        Self {
            address: server.address().to_owned(),
            token: server.token().to_owned(),
            replace: server.mode() == RemoteMode::Replace,
            call_timeout: server.call_timeout(),
        }
    }

    fn config(&self, session: &str) -> RunnerServerConfig {
        let mut config = RunnerServerConfig::listen(self.address.clone())
            .token(self.token.clone())
            .session(session);
        if self.replace {
            config = config.replace();
        }
        if let Some(timeout) = self.call_timeout {
            config = config.call_timeout(timeout);
        }
        config
    }
}

fn listeners_of_session(servers: &[RunnerServer], session: &str) -> Vec<Listener> {
    servers
        .iter()
        .filter(|s| s.session() == Some(session))
        .map(Listener::of)
        .collect()
}

fn listener_path(home: &Path, session: &str) -> PathBuf {
    home.join("sessions").join(format!("{session}.listeners"))
}

fn listener_writer(tx: UnboundedSender<AppEvent>) -> UnboundedSender<(PathBuf, Vec<Listener>)> {
    let (writes, mut pending) = unbounded_channel::<(PathBuf, Vec<Listener>)>();
    nanocode_platform::spawn_task(async move {
        while let Some((path, listeners)) = pending.recv().await {
            let res: Result<()> = if listeners.is_empty() {
                match nanocode_executor::fs::remove_file(&path).await {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
                    _ => Ok(()),
                }
            } else {
                match serde_json::to_vec(&listeners) {
                    Ok(bytes) => write_private(&path, &bytes).await,
                    Err(e) => Err(e.into()),
                }
            };
            if let Err(error) = res
                && tx
                    .send(AppEvent::Notice(
                        NoticeLevel::Error,
                        format!(
                            "could not save runner listeners to {}: {error}",
                            path.display()
                        ),
                    ))
                    .is_err()
            {
                break;
            }
        }
    });
    writes
}

async fn restore_listeners_task(runtime: Nanocode, home: PathBuf, session: String) -> AppEvent {
    let path = listener_path(&home, &session);
    let saved = match nanocode_executor::fs::read(&path).await {
        Ok(bytes) => serde_json::from_slice::<Vec<Listener>>(&bytes).map_err(|e| e.to_string()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
    };
    let saved = match saved {
        Ok(saved) => saved,
        Err(error) => {
            return AppEvent::ListenersRestored {
                session,
                saved: Vec::new(),
                opened: Vec::new(),
                failures: vec![format!("could not read {}: {error}", path.display())],
            };
        }
    };
    let mut opened = Vec::new();
    let mut failures = Vec::new();
    for listener in &saved {
        if runtime
            .runner_servers()
            .iter()
            .any(|s| s.address() == listener.address)
        {
            continue;
        }
        match runtime.listen_for_runners(listener.config(&session)).await {
            Ok(server) => opened.push(server),
            Err(error) => failures.push(format!("{}: {error}", listener.address)),
        }
    }
    AppEvent::ListenersRestored {
        session,
        saved,
        opened,
        failures,
    }
}

pub(crate) mod reload {
    use std::{collections::HashMap, io, path::PathBuf};

    use nanocode::{
        ExecutorSelection, ModelSelection, Runner, RunnerSpec, ServiceTier, Thinking,
        agent::input::Prompt,
    };
    use nanocode_tui::{
        composer::EditorMode,
        queue::{QueueKind, QueueState, QueuedPrompt},
        theme::Theme,
        transcript::NoticeLevel,
    };
    use serde::{Deserialize, Serialize};

    use super::{App, AppEvent, write_private};
    use crate::host::Result;

    #[derive(Serialize, Deserialize)]
    pub(crate) struct State {
        pub session: Option<String>,
        pub model: ModelSelection,
        pub thinking: Thinking,
        pub tier: ServiceTier,
        pub moved: bool,
        draft: String,
        attachments: Vec<PathBuf>,
        prompts: Vec<SavedPrompt>,
        next_local: u64,
        hold_queue: bool,
        stashed_draft: Option<String>,
        pending_switch: Option<(ModelSelection, Thinking, ServiceTier)>,
        theme: Theme,
        side: Option<crate::side::SavedSide>,
        focus: Option<nanocode::subagents::AgentId>,
        #[serde(default)]
        pub(super) executor: SavedExecutor,
        #[serde(default)]
        pub(super) hands: Vec<SavedHand>,
        #[serde(default)]
        pub provider: Option<String>,
        #[serde(default)]
        pending_provider: Option<String>,
        #[serde(default)]
        vim: bool,
    }

    #[derive(Serialize, Deserialize)]
    pub(super) struct SavedHand {
        endpoint: String,
        token: String,
        name: Option<String>,
        replace: bool,
        call_timeout_ms: Option<u64>,
    }

    impl From<RunnerSpec> for SavedHand {
        fn from(spec: RunnerSpec) -> Self {
            Self {
                endpoint: spec.endpoint,
                token: spec.token,
                name: spec.name,
                replace: spec.replace,
                call_timeout_ms: spec
                    .call_timeout
                    .map(|t| u64::try_from(t.as_millis()).unwrap_or(u64::MAX)),
            }
        }
    }

    impl SavedHand {
        fn runner(self) -> Runner {
            let mut r = Runner::connect(self.endpoint).token(self.token);
            if let Some(name) = self.name {
                r = r.name(name);
            }
            if let Some(ms) = self.call_timeout_ms {
                r = r.call_timeout(std::time::Duration::from_millis(ms));
            }
            if self.replace {
                r.replace()
            } else {
                r.alongside()
            }
        }
    }

    #[derive(Serialize, Deserialize)]
    struct SavedPrompt {
        id: String,
        text: String,
        prompt: Prompt,
        steer: bool,
        durable: bool,
        #[serde(default)]
        attachments: Vec<PathBuf>,
    }

    #[derive(Default, Serialize, Deserialize)]
    pub(super) enum SavedExecutor {
        #[default]
        Local,
        Names(Vec<String>),
        All,
    }

    pub(crate) async fn read(path: &std::path::Path) -> Result<State> {
        Ok(serde_json::from_slice(
            &nanocode_executor::fs::read(path).await?,
        )?)
    }

    impl App {
        pub(super) fn reload_executor(&self) -> SavedExecutor {
            match self.agent.as_ref().map(|a| {
                self.host
                    .runtime
                    .runner_pool()
                    .code_mode_executors()
                    .selection(a.session_id())
            }) {
                Some(ExecutorSelection::Executor(name)) => {
                    SavedExecutor::Names(vec![name.to_string()])
                }
                _ => SavedExecutor::Local,
            }
        }

        pub(super) fn request_reload(&mut self, broadcast: bool) {
            if !cfg!(unix) {
                self.notice(
                    NoticeLevel::Error,
                    "reload is not supported on this platform",
                );
                return;
            }
            if self.host.config.store.is_none() {
                self.notice(
                    NoticeLevel::Warning,
                    "reload requires a saved session; restart without --ephemeral",
                );
                return;
            }
            self.reload = true;
            self.reload_all = broadcast;
            self.quit = true;
        }

        pub(super) fn reload_state(&self) -> State {
            State {
                session: self.session_id(),
                model: self.model.clone(),
                thinking: self.thinking,
                tier: self.tier,
                moved: self.moved,
                draft: self.composer.text().to_owned(),
                attachments: self.attachments.clone(),
                prompts: self
                    .queue
                    .items()
                    .iter()
                    .filter(|i| !(i.kind == QueueKind::Steer && i.state == QueueState::Sent))
                    .map(|item| {
                        let attachments = self
                            .attachments_by_id
                            .get(&item.id)
                            .cloned()
                            .unwrap_or_default();
                        let (prompt, durable) =
                            self.resumes.get(&item.id).cloned().unwrap_or_else(|| {
                                (crate::extras::prompt_for(&item.text, &attachments), false)
                            });
                        SavedPrompt {
                            id: item.id.clone(),
                            text: item.text.clone(),
                            prompt,
                            steer: item.kind == QueueKind::Steer,
                            durable,
                            attachments,
                        }
                    })
                    .collect(),
                next_local: self.next_local,
                hold_queue: self.hold_queue,
                stashed_draft: self.stashed_draft.clone(),
                pending_switch: self
                    .pending_switch
                    .clone()
                    .map(|(m, th, ti, _)| (m, th, ti)),
                theme: self.theme.clone(),
                side: self.panes.saved(),
                focus: self.focus,
                executor: self.reload_executor(),
                hands: self.reload_hands(),
                provider: self.route.provider().map(str::to_owned),
                pending_provider: self
                    .pending_switch
                    .as_ref()
                    .and_then(|(_, _, _, route)| route.provider())
                    .map(str::to_owned),
                vim: self.composer.editor_mode() == EditorMode::Vim,
            }
        }

        pub(super) fn reload_hands(&self) -> Vec<SavedHand> {
            self.host
                .runtime
                .runner_pool()
                .connected_hands()
                .into_iter()
                .map(SavedHand::from)
                .collect()
        }

        pub(super) fn restore_reload(&mut self, state: State) {
            if let Some(session) = &state.session {
                let selection = match state.executor {
                    SavedExecutor::Names(names) => names
                        .into_iter()
                        .next()
                        .map_or(ExecutorSelection::Local, |n| {
                            ExecutorSelection::Executor(n.into())
                        }),
                    SavedExecutor::Local | SavedExecutor::All => ExecutorSelection::Local,
                };
                self.host
                    .runtime
                    .runner_pool()
                    .code_mode_executors()
                    .select(session, Some(selection));
            }
            let registered: Vec<_> = self
                .host
                .runtime
                .list_runners()
                .into_iter()
                .map(|r| r.name)
                .collect();
            for hand in state.hands {
                if hand.name.as_ref().is_some_and(|n| registered.contains(n)) {
                    continue;
                }
                let runtime = self.host.runtime.clone();
                let runner = hand.runner();
                self.spawn_event(async move {
                    let (level, msg) = match runtime.connect_runner(runner).await {
                        Ok(h) => (
                            NoticeLevel::Info,
                            format!("reconnected hand {}", h.info().name),
                        ),
                        Err(e) => (NoticeLevel::Error, format!("hand reconnection failed: {e}")),
                    };
                    AppEvent::Notice(level, msg)
                });
            }
            if state.vim {
                self.composer.set_editor_mode(EditorMode::Vim);
            }
            self.composer.set_text(state.draft);
            self.attachments = state.attachments;
            self.next_local = state.next_local;
            self.hold_queue = state.hold_queue;
            self.stashed_draft = state.stashed_draft;
            self.pending_switch = match (
                state.pending_switch,
                crate::host::Route::of(state.pending_provider.as_deref()),
            ) {
                (Some((m, th, ti)), Ok(route)) => Some((m, th, ti, route)),
                (Some(_), Err(error)) => {
                    self.notice(NoticeLevel::Error, error.to_string());
                    None
                }
                (None, _) => None,
            };
            self.theme.set_mode(state.theme.mode());
            self.reload_side = state.side;
            self.reload_focus = state.focus;
            self.resumes = HashMap::new();
            for item in state.prompts {
                self.attachments_by_id
                    .insert(item.id.clone(), item.attachments);
                self.resumes
                    .insert(item.id.clone(), (item.prompt, item.durable));
                self.queue.push(QueuedPrompt {
                    id: item.id,
                    text: item.text,
                    kind: if item.steer {
                        QueueKind::Steer
                    } else {
                        QueueKind::FollowUp
                    },
                    state: QueueState::Pending,
                });
            }
        }
    }

    #[cfg(unix)]
    pub(super) struct Instance {
        socket: std::sync::Arc<nanocode_executor::UnixDatagram>,
        path: PathBuf,
        listener: nanocode_executor::JoinHandle<()>,
    }

    #[cfg(unix)]
    const REQUEST: &[u8] = b"reload";

    #[cfg(unix)]
    impl Instance {
        pub(super) fn start(tx: nanocode_sync::mpsc::UnboundedSender<AppEvent>) -> Result<Self> {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            let dir = std::env::temp_dir()
                .join(format!("nanocode-{}", nanocode_platform::unix::user_id()));
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)?;
            if std::fs::metadata(&dir)?.permissions().mode() & 0o077 != 0 {
                return Err(format!("reload directory {} must be private", dir.display()).into());
            }
            let path = dir.join(format!("{}.sock", std::process::id()));
            if let Err(e) = std::fs::remove_file(&path)
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(e.into());
            }
            let socket = std::sync::Arc::new(nanocode_executor::UnixDatagram::bind(&path)?);
            let receiver = socket.clone();
            let listener = nanocode_platform::spawn_task(async move {
                let mut msg = [0; REQUEST.len() + 1];
                loop {
                    match receiver.recv(&mut msg).await {
                        Ok(len) if &msg[..len] == REQUEST => {
                            if tx.send(AppEvent::Reload).is_err() {
                                break;
                            }
                        }
                        Ok(_) => {}
                        Err(e) => {
                            drop(tx.send(AppEvent::Notice(
                                NoticeLevel::Error,
                                format!("reload listener: {e}"),
                            )));
                            break;
                        }
                    }
                }
            });
            Ok(Self {
                socket,
                path,
                listener,
            })
        }

        pub(super) async fn broadcast(&self) -> Result<()> {
            let mut entries = nanocode_executor::fs::read_dir(
                self.path.parent().ok_or("reload socket has no directory")?,
            )
            .await?;
            let mut failures = Vec::new();
            while let Some(entry) = entries.next_entry().await? {
                let path = entry.path();
                if path == self.path || path.extension().is_none_or(|e| e != "sock") {
                    continue;
                }
                match self.socket.send_to(REQUEST, &path).await {
                    Ok(_) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                        ) =>
                    {
                        if let Err(e) = nanocode_executor::fs::remove_file(&path).await
                            && e.kind() != io::ErrorKind::NotFound
                        {
                            failures.push(format!("{}: {e}", path.display()));
                        }
                    }
                    Err(e) => failures.push(format!("{}: {e}", path.display())),
                }
            }
            if !failures.is_empty() {
                return Err(failures.join("\n").into());
            }
            Ok(())
        }

        pub(super) async fn save(&self, state: &State) -> Result<PathBuf> {
            let path = self.path.with_extension("json");
            write_private(&path, &serde_json::to_vec(state)?).await?;
            Ok(path)
        }

        pub(super) async fn close(self) -> Result<()> {
            self.listener.abort();
            drop(self.listener.await);
            drop(self.socket);
            nanocode_executor::fs::remove_file(self.path).await?;
            Ok(())
        }
    }

    #[cfg(not(unix))]
    pub(super) struct Instance;

    #[cfg(not(unix))]
    impl Instance {
        pub(super) fn start(_: nanocode_sync::mpsc::UnboundedSender<AppEvent>) -> Result<Self> {
            Ok(Self)
        }
        pub(super) async fn broadcast(&self) -> Result<()> {
            Err("reload is not supported on this platform".into())
        }
        pub(super) async fn save(&self, _: &State) -> Result<PathBuf> {
            Err("reload is not supported on this platform".into())
        }
        pub(super) async fn close(self) -> Result<()> {
            Ok(())
        }
    }
}

pub enum AppEvent {
    Reload,
    TempoLoaded,
    Compacted {
        since: usize,
    },
    TurnStarted {
        generation: u64,
        control: TurnControl,
    },
    RoutedTurn {
        generation: u64,
        id: String,
        control: TurnControl,
    },
    Files(std::result::Result<Vec<String>, String>),
    RexPanes(std::result::Result<Vec<crate::rex_mentions::Pane>, crate::rex::Error>),
    ShellOutput {
        index: usize,
        bytes: Vec<u8>,
    },
    ShellDone {
        index: usize,
        result: std::result::Result<(i32, bool), String>,
    },
    ImagePasted(std::result::Result<PathBuf, String>),
    TurnFinished {
        generation: u64,
        result: std::result::Result<TurnResult, String>,
    },
    PromptFailed {
        generation: u64,
        error: String,
        text: Option<String>,
    },
    PromptBlocked {
        generation: u64,
        error: String,
        durable: bool,
        claimed: bool,
        blocked: PendingTurn,
    },
    OwnerMoved {
        generation: u64,
    },
    Recovered {
        generation: u64,
        result: std::result::Result<Vec<PendingTurn>, String>,
        error: String,
        durable: bool,
        blocked: PendingTurn,
    },
    SteerSent {
        id: String,
        result: std::result::Result<(), String>,
    },
    RunnerListening(std::result::Result<RunnerServer, String>),
    ListenersRestored {
        session: String,
        saved: Vec<Listener>,
        opened: Vec<RunnerServer>,
        failures: Vec<String>,
    },
    SyncListeners,
    AgentReady(Box<Ready>),
    AgentFailed(String),
    Sessions(std::result::Result<Vec<SessionSummary>, String>),
    RexResume {
        generation: u64,
        session_id: String,
        result: std::result::Result<Option<String>, crate::rex::Error>,
    },
    Btw {
        id: u64,
        update: BtwUpdate,
    },
    Side {
        pane: u64,
        update: crate::side::SideUpdate,
    },
    Subagent(ScopedAgentUpdate),
    FocusReady(Box<crate::focus::FocusReady>),
    Title {
        session: String,
        update: crate::naming::TitleUpdate,
    },
    AgentStopped {
        root: String,
        id: nanocode::subagents::AgentId,
        result: std::result::Result<Vec<nanocode::subagents::AgentId>, String>,
    },
    AgentDirectory {
        root: String,
        result: std::result::Result<Vec<nanocode::subagents::AgentDirectoryEntry>, String>,
    },
    AgentsListed {
        root: String,
        result: std::result::Result<String, String>,
    },
    Notice(NoticeLevel, String),
    Applied(std::result::Result<(ModelSelection, Thinking, ServiceTier, String), String>),
    HostEditFinished {
        id: u64,
        outcome: crate::nvim::HostEditOutcome,
    },
}

impl AppEvent {
    const fn kind(&self) -> &'static str {
        match self {
            Self::Reload => "reload",
            Self::TempoLoaded => "tempo_loaded",
            Self::Compacted { .. } => "compacted",
            Self::TurnStarted { .. } => "turn_started",
            Self::RoutedTurn { .. } => "routed_turn",
            Self::Files(_) => "files",
            Self::RexPanes(_) => "rex_panes",
            Self::ShellOutput { .. } => "shell_output",
            Self::ShellDone { .. } => "shell_done",
            Self::ImagePasted(_) => "image_pasted",
            Self::TurnFinished { .. } => "turn_finished",
            Self::PromptFailed { .. } => "prompt_failed",
            Self::PromptBlocked { .. } => "prompt_blocked",
            Self::Recovered { .. } => "recovered",
            Self::OwnerMoved { .. } => "owner_moved",
            Self::SteerSent { .. } => "steer_sent",
            Self::RunnerListening(_) => "runner_listening",
            Self::ListenersRestored { .. } => "listeners_restored",
            Self::SyncListeners => "sync_listeners",
            Self::AgentReady(_) => "agent_ready",
            Self::AgentFailed(_) => "agent_failed",
            Self::Sessions(_) => "sessions",
            Self::RexResume { .. } => "rex_resume",
            Self::Btw { .. } => "btw",
            Self::Side { .. } => "side",
            Self::Subagent(_) => "subagent",
            Self::FocusReady(_) => "focus_ready",
            Self::Title { .. } => "title",
            Self::AgentStopped { .. } => "agent_stopped",
            Self::AgentDirectory { .. } => "agent_directory",
            Self::AgentsListed { .. } => "agents_listed",
            Self::Notice(..) => "notice",
            Self::Applied(_) => "applied",
            Self::HostEditFinished { .. } => "host_edit_finished",
        }
    }
}

pub enum BtwUpdate {
    Message(String),
    Done,
    Failed(String),
}

pub struct Ready {
    pub agent: Agent,
    pub events: AgentEvents,
    pub model: ModelSelection,
    pub route: Route,
    pub thinking: Thinking,
    pub tier: ServiceTier,
    pub history: Option<Vec<TranscriptItem>>,
    pub notice: String,
    pub reset_transcript: bool,
    pub pending: Vec<PendingTurn>,
    pub prompts: Vec<String>,
}

impl Ready {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fresh(
        agent: Agent,
        events: AgentEvents,
        model: ModelSelection,
        route: Route,
        thinking: Thinking,
        tier: ServiceTier,
        notice: String,
        reset_transcript: bool,
    ) -> Self {
        Self {
            agent,
            events,
            model,
            route,
            thinking,
            tier,
            history: None,
            notice,
            reset_transcript,
            pending: Vec::new(),
            prompts: Vec::new(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct PendingTurn {
    pub id: String,
    pub text: String,
    pub prompt: Prompt,
    #[serde(default)]
    pub shown: bool,
}

pub enum TurnState {
    Idle,
    Starting(Instant),
    External(Instant),
    Running {
        control: TurnControl,
        since: Instant,
    },
}

pub(crate) enum Unseen {
    Nothing,
    Done(String),
    Failed(String),
}

struct HostEdit {
    id: u64,
    path: PathBuf,
    original: String,
    task: nanocode_executor::JoinHandle<()>,
}

impl Drop for HostEdit {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub enum PickerPurpose {
    Model(Vec<models::Choice>),
    LoadingTempo,
    Tempo(Vec<models::Choice>),
    Harness,
    Thinking(ModelSelection, Route),
    Tier(ModelSelection, Thinking, Route),
    Session(crate::sessions::SessionPicker),
    Recent(Vec<String>),
    Theme,
    Skill(Vec<String>),
    Rewind(Vec<crate::rewind::Rewind>),
    Help(Vec<Option<crate::slash::HelpEntry>>),
    StatusLine,
    Login,
    Agents(Vec<Option<nanocode::subagents::AgentId>>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Escape {
    Interrupt,
    Clear,
    Rewind,
}

impl Escape {
    const fn window(self) -> Duration {
        match self {
            Self::Interrupt | Self::Rewind => ESCAPE_INTERRUPT_WINDOW,
            Self::Clear => ESCAPE_CLEAR_WINDOW,
        }
    }

    const fn hint(self) -> &'static str {
        match self {
            Self::Interrupt => "esc again to interrupt",
            Self::Clear => "esc again to clear",
            Self::Rewind => "esc again to rewind",
        }
    }
}

pub enum Overlay {
    Picker(PickerPurpose, Picker),
    Dial {
        model: ModelSelection,
        route: Route,
        levels: Vec<Thinking>,
        then_tier: bool,
        dial: EffortDial,
    },
    Help(usize),
}

pub struct Launch {
    pub host: Host,
    pub model: ModelSelection,
    pub route: Route,
    pub thinking: Thinking,
    pub tier: ServiceTier,
    pub resume: Option<String>,
    pub pick_session: bool,
    pub name: Option<String>,
    pub prompt: Option<String>,
    pub history_path: Option<PathBuf>,
    pub home: PathBuf,
    pub thinking_override: Option<Thinking>,
    pub tier_override: Option<ServiceTier>,
    pub reload: Option<reload::State>,
    pub reload_path: Option<PathBuf>,
    pub runner_events: UnboundedReceiver<RunnerEvent>,
    pub tab_notice: Option<String>,
    pub last_session: crate::slash::LastSession,
    pub style: crate::slash::Style,
    pub vim: bool,
}

pub struct App {
    pub host: Host,
    pub agent: Option<Agent>,
    pub events: Option<(u64, AgentEvents)>,
    pub generation: u64,
    pub model: ModelSelection,
    pub route: Route,
    pub thinking: Thinking,
    pub tier: ServiceTier,
    pub transcript: Transcript,
    pub mapper: EventMapper,
    pub composer: Composer,
    pub queue: Queue,
    pub turn: TurnState,
    pub overlay: Option<Overlay>,
    pub tree: AgentTree,
    pub show_tree: bool,
    pub quiet: bool,
    pub show_panel: bool,
    pub(crate) panel_refresh: bool,
    pub theme: Theme,
    pub status: Option<(String, Instant)>,
    pub starting: bool,
    pub pending_switch: Option<(ModelSelection, Thinking, ServiceTier, Route)>,
    pub spinner: Spinner,
    toggle_mouse: bool,
    pub(crate) home: PathBuf,
    pub(crate) finder: Option<crate::extras::Finder>,
    pub(crate) finder_dismissed: Option<usize>,
    pub(crate) command_choice: Option<crate::commands::Choice>,
    pub(crate) workspace_files: Option<Vec<String>>,
    pub(crate) workspace_skills: Option<Vec<String>>,
    pub(crate) files_loading: bool,
    pub(crate) finder_panes: crate::rex_mentions::FinderPanes,
    pub(crate) attachments: Vec<PathBuf>,
    attachments_by_id: HashMap<String, Vec<PathBuf>>,
    next_attachments: Vec<PathBuf>,
    resumes: HashMap<String, (Prompt, bool)>,
    resuming: bool,
    hold_queue: bool,
    moved: bool,
    reload_file: Option<PathBuf>,
    reloaded: bool,
    pub(crate) pending_copy: Option<(String, &'static str)>,
    pub(crate) interrupting: bool,
    thinking_override: Option<Thinking>,
    tier_override: Option<ServiceTier>,
    awaiting_terminal: bool,
    pub(crate) unseen: Unseen,
    resumable: Option<String>,
    computer_use_notice: Option<String>,
    listeners: Option<(String, Vec<Listener>)>,
    listener_writes: UnboundedSender<(PathBuf, Vec<Listener>)>,
    pub(crate) codex_callbacks: Option<nanocode_sync::mpsc::WeakSender<String>>,
    pub(crate) claude_callbacks: Option<nanocode_sync::mpsc::WeakSender<String>>,
    pub(crate) google_codes: Option<nanocode_sync::mpsc::WeakUnboundedSender<String>>,
    pub(crate) session_started: bool,
    pub(crate) tx: UnboundedSender<AppEvent>,
    pub(crate) quit: bool,
    reload: bool,
    reload_all: bool,
    pub(crate) submissions: nanocode_executor::JoinSet<()>,
    reload_side: Option<crate::side::SavedSide>,
    pub(crate) reload_focus: Option<nanocode::subagents::AgentId>,
    quit_armed: Option<Instant>,
    esc_armed: Option<(Escape, Instant)>,
    pub(crate) shells: Vec<crate::extras::Shell>,
    stashed_draft: Option<String>,
    host_edit: Option<HostEdit>,
    dragging: Option<bool>,
    autoscroll_at: Option<Instant>,
    pub(crate) clock_deadline: Option<Instant>,
    pub(crate) btw: HashMap<u64, (Option<nanocode::subagents::AgentId>, usize)>,
    pub(crate) next_btw: u64,
    next_local: u64,
    history_path: Option<PathBuf>,
    spans: crate::telemetry::TurnSpans,
    pub(crate) focus: Option<nanocode::subagents::AgentId>,
    pub(crate) views: HashMap<nanocode::subagents::AgentId, crate::focus::SubagentView>,
    pub(crate) panes: crate::side::Panes,
    pub(crate) naming: Option<crate::naming::Naming>,
    pub(crate) rex_tab_titles: Option<nanocode_sync::watch::Sender<String>>,
    pub(crate) rewinds: Vec<crate::rewind::Rewind>,
    pub(crate) boundary: Option<crate::rewind::Before>,
    pub(crate) slash: crate::slash::Slash,
}

#[inline(never)]
pub async fn run(launch: Launch, mut terminal: TerminalSession) -> Result<()> {
    Box::pin(async move {
        let (tx, mut rx) = unbounded_channel();
        let history = launch
            .history_path
            .as_ref()
            .map(|p| crate::history::load(p))
            .unwrap_or_default();
        let mut app = App {
            host: launch.host.clone(),
            agent: None,
            events: None,
            generation: 0,
            model: launch.model.clone(),
            route: launch.route,
            thinking: launch.thinking,
            tier: launch.tier,
            transcript: new_transcript(false),
            mapper: EventMapper::default(),
            composer: Composer::new(
                if launch.style.theme.placeholder() {
                    "Ask anything · / for commands"
                } else {
                    ""
                },
                History::new(history),
            )
            .bare(!launch.style.theme.markers()),
            queue: Queue::default(),
            turn: TurnState::Idle,
            overlay: None,
            tree: AgentTree::default(),
            show_tree: true,
            quiet: false,
            show_panel: true,
            panel_refresh: false,
            theme: launch.style.theme,
            status: None,
            starting: true,
            pending_switch: None,
            spinner: Spinner::new(Instant::now(), SPINNER_FRAME),
            toggle_mouse: false,
            home: launch.home.clone(),
            finder: None,
            finder_dismissed: None,
            command_choice: None,
            workspace_files: None,
            workspace_skills: None,
            files_loading: false,
            finder_panes: Default::default(),
            attachments: Vec::new(),
            attachments_by_id: HashMap::new(),
            next_attachments: Vec::new(),
            resumes: HashMap::new(),
            resuming: false,
            hold_queue: false,
            moved: false,
            reload_file: None,
            reloaded: launch.reload.is_some(),
            pending_copy: None,
            interrupting: false,
            thinking_override: launch.thinking_override,
            tier_override: launch.tier_override,
            awaiting_terminal: false,
            unseen: Unseen::Nothing,
            resumable: None,
            computer_use_notice: None,
            listeners: None,
            listener_writes: listener_writer(tx.clone()),
            rex_tab_titles: crate::naming::rex_tab_titles(tx.clone()),
            codex_callbacks: None,
            claude_callbacks: None,
            google_codes: None,
            session_started: false,
            tx,
            quit: false,
            reload: false,
            reload_all: false,
            submissions: nanocode_executor::JoinSet::new(),
            reload_side: None,
            reload_focus: None,
            quit_armed: None,
            esc_armed: None,
            shells: Vec::new(),
            stashed_draft: None,
            host_edit: None,
            dragging: None,
            autoscroll_at: None,
            clock_deadline: None,
            btw: HashMap::new(),
            next_btw: 0,
            next_local: 0,
            history_path: launch.history_path.clone(),
            spans: crate::telemetry::TurnSpans::default(),
            focus: None,
            views: HashMap::new(),
            panes: crate::side::Panes::default(),
            naming: launch
                .name
                .map(|title| crate::naming::Naming::Chosen { title }),
            rewinds: Vec::new(),
            boundary: None,
            slash: crate::slash::Slash {
                statusline: launch.style.statusline,
                ..crate::slash::Slash::default()
            },
        };
        if launch.vim || launch.style.vim {
            app.composer.set_editor_mode(EditorMode::Vim);
        }
        if !terminal.options().alternate_screen {
            app.transcript.keep_scrollback();
        }
        if let Some(state) = launch.reload {
            app.restore_reload(state);
        }
        for server in app.host.runtime.runner_servers() {
            app.notice(NoticeLevel::Info, crate::host::listener_notice(&server));
        }
        if let Some(msg) = launch.tab_notice {
            app.notice(NoticeLevel::Info, msg);
        }
        app.show_last_session(launch.last_session);
        forward_runners(launch.runner_events, app.tx.clone());
        if let Some(notices) = app.host.config.clients.notifying() {
            forward_notices(notices, app.tx.clone());
        }
        app.welcome_wallet();
        crate::update::notify(app.tx.clone());
        if let Some(updates) = app.host.runtime.take_subagent_updates() {
            forward_subagents(updates, app.tx.clone());
        }
        if let Some(prompt) = launch.prompt.clone().filter(|p| !p.trim().is_empty()) {
            app.enqueue(QueueKind::FollowUp, prompt);
        }
        if launch.pick_session {
            app.starting = false;
            app.open_session_picker();
            if let Some(path) = launch.reload_path {
                nanocode_executor::fs::remove_file(path).await?;
            }
        } else if app.host.runtime.runner_pool().awaiting_replacement() {
            if let Some(path) = launch.reload_path {
                nanocode_executor::fs::remove_file(path).await?;
            }
            app.notice(
                NoticeLevel::Info,
                "waiting for a hand to connect; the session starts on it",
            );
            app.connect(launch.resume.clone());
        } else {
            app.reload_file = launch.reload_path;
            app.connect(launch.resume.clone());
        }
        let mut instance = None;
        let outcome = app.event_loop(&mut terminal, &mut rx, &mut instance).await;
        if !app.reload
            && let Err(e) = app.forget_resume(&mut terminal)
        {
            eprintln!("nanocode: could not clear the resume command: {e}");
        }
        if let Err(e) = terminal.close(&app.transcript.release_scrollback()) {
            eprintln!("nanocode: could not print the transcript: {e}");
        }
        let session = app.session_id();
        let moved = app.moved;
        let executor = app.reload.then(|| app.reload_executor());
        let hands = app.reload.then(|| app.reload_hands());
        if app.reload_all
            && let Some(inst) = &instance
            && let Err(e) = inst.broadcast().await
        {
            eprintln!("nanocode: could not reload every window: {e}");
        }
        if let Some(agent) = app.agent.as_ref()
            && let Err(e) = agent.flush().await
            && !moved
        {
            eprintln!("nanocode: could not flush the session: {e}");
        }
        let left = app.reload && outcome.is_ok() && leave_commands(&app.host).await;
        if !left {
            if let Err(e) = app.host.runtime.shutdown().await
                && !moved
            {
                eprintln!("nanocode: shutdown did not complete cleanly: {e}");
            }
            while let Some(res) = app.submissions.join_next().await {
                if let Err(e) = res {
                    eprintln!("nanocode: prompt task failed during shutdown: {e}");
                }
            }
        }
        if app.reload && outcome.is_ok() {
            while let Some((generation, event)) = app.next_buffered_event() {
                app.generated_event(generation, &event);
            }
            while let Ok(event) = rx.try_recv() {
                match event {
                    AppEvent::SteerSent { .. } => {
                        app.handle_app(event);
                    }
                    AppEvent::Side {
                        pane,
                        update:
                            update @ (crate::side::SideUpdate::Event(_)
                            | crate::side::SideUpdate::Forked(_)
                            | crate::side::SideUpdate::Restored { .. }),
                    } => {
                        app.side_update(pane, update);
                    }
                    _ => {}
                }
            }
            let mut state = app.reload_state();
            if let Some(executor) = executor {
                state.executor = executor;
            }
            if let Some(hands) = hands {
                state.hands = hands;
            }
            let inst = instance.ok_or("reload before the reload socket started")?;
            let state = inst.save(&state).await?;
            inst.close().await?;
            return Err(reload_exec(session, state).into());
        }
        if let Some(inst) = instance {
            inst.close().await?;
        }
        if let Some(s) = session {
            eprintln!("{} resume {s}", invoked_name());
        }
        outcome
    })
    .await
}

async fn leave_commands(host: &Host) -> bool {
    if let Some(store) = host.config.store.as_ref()
        && let Err(e) = store.flush().await
    {
        eprintln!("nanocode: could not flush the session store: {e}");
        return false;
    }
    match crate::leave_commands() {
        Ok(left) => left,
        Err(e) => {
            eprintln!("nanocode: reload stops the running commands: {e}");
            false
        }
    }
}

fn invoked_name() -> String {
    std::env::args_os()
        .next()
        .and_then(|a| {
            Path::new(&a)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "nanocode".to_owned())
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join(name))
        .find(|c| c.is_file())
}

fn resume_command(session: &str) -> io::Result<Option<(Vec<String>, String)>> {
    let name = invoked_name();
    let program = match find_on_path(&name) {
        Some(_) => OsString::from(name),
        None => std::env::current_exe()?.into_os_string(),
    };
    let cwd = std::env::current_dir()?.into_os_string();
    let argv = [program, "--resume".into(), session.into()]
        .into_iter()
        .chain(session_args(None))
        .map(|a| a.into_string().ok())
        .collect::<Option<Vec<_>>>();
    Ok(argv.zip(cwd.into_string().ok()))
}

fn session_args(session: Option<&str>) -> Vec<OsString> {
    let mut args = Vec::new();
    let mut original = std::env::args_os().skip(1).peekable();
    while let Some(arg) = original.next() {
        let text = arg.to_string_lossy().into_owned();
        if text == "--" {
            break;
        }
        let (definition, inline) = if let Some(long) = text.strip_prefix("--") {
            let (name, value) = long
                .split_once('=')
                .map_or((long, None), |(n, v)| (n, Some(v)));
            (
                crate::cli::COMMAND
                    .arguments()
                    .find(|a| a.get_long() == Some(name)),
                value.is_some(),
            )
        } else if let Some(short) = text.strip_prefix('-').filter(|s| !s.is_empty()) {
            let mut chars = short.chars();
            let flag = chars.next();
            (
                crate::cli::COMMAND
                    .arguments()
                    .find(|a| a.get_short() == flag),
                !chars.as_str().is_empty(),
            )
        } else {
            continue;
        };
        let Some(definition) = definition else {
            args.push(arg);
            continue;
        };
        let value = (!inline && definition.takes_value())
            .then(|| {
                let required = definition.requires_value();
                let present = original
                    .peek()
                    .is_some_and(|n| !n.to_string_lossy().starts_with('-'));
                (required || present).then(|| original.next()).flatten()
            })
            .flatten();
        if matches!(
            definition.id(),
            "resume" | "continue_last" | "name" | "reload_state"
        ) {
            continue;
        }
        args.push(arg);
        args.extend(value);
    }
    if let Some(session) = session {
        args.extend([OsString::from("--resume"), session.into()]);
    }
    args
}

#[cfg(unix)]
fn reload_exec(session: Option<String>, state: PathBuf) -> String {
    use std::os::unix::process::CommandExt;
    let name = invoked_name();
    let program = match find_on_path(&name).map_or_else(std::env::current_exe, Ok) {
        Ok(p) => p,
        Err(e) => return format!("reload failed to locate nanocode: {e}"),
    };
    let mut args = session_args(session.as_deref());
    args.extend([
        OsString::from("--reload-state"),
        state.clone().into_os_string(),
    ]);
    let mut command = std::process::Command::new(&program);
    command.args(args);
    if let Some(token) = nanocode_sys::environment::taken(crate::RESUME_TOKEN) {
        command.env(crate::RESUME_TOKEN, token);
    }
    let error = command.exec();
    format!(
        "reload failed to start {}: {error}; saved window state: {}",
        program.display(),
        state.display()
    )
}

#[cfg(not(unix))]
fn reload_exec(session: Option<String>, _: PathBuf) -> String {
    match session {
        Some(s) => format!(
            "reload is not supported on this platform; run {} resume {s}",
            invoked_name()
        ),
        None => "reload is not supported on this platform".to_owned(),
    }
}

fn runner_status_label(status: &RunnerStatus) -> String {
    match status {
        RunnerStatus::Connecting => "connecting".to_owned(),
        RunnerStatus::Ready => "connected".to_owned(),
        RunnerStatus::Disconnected => "disconnected".to_owned(),
        RunnerStatus::Failed(error) => format!("failed: {error}"),
    }
}

fn runner_info(info: &RunnerInfo, runs_cells: Option<bool>) -> String {
    let workspace = info
        .workspace
        .as_ref()
        .map_or_else(|| "pending workspace".into(), |w| w.display().to_string());
    let kind = match (info.protocol, runs_cells) {
        (RunnerProtocol::CodeMode, Some(true)) => "script-capable hand",
        (RunnerProtocol::CodeMode, Some(false)) => "tools-only hand",
        (RunnerProtocol::CodeMode, None) => "hand",
        (RunnerProtocol::Tools, _) => "legacy mount",
    };
    format!(
        "{} {} ({kind}, {}, {:?}, {} tools, {workspace})",
        info.name,
        runner_status_label(&info.status),
        info.endpoint,
        info.mode,
        info.tool_count
    )
}

fn forward_runners(mut events: UnboundedReceiver<RunnerEvent>, tx: UnboundedSender<AppEvent>) {
    nanocode_platform::spawn_task(async move {
        while let Some(event) = events.recv().await {
            let (level, msg) = match event {
                RunnerEvent::StatusChanged { info } => {
                    (NoticeLevel::Info, runner_info(&info, None))
                }
                RunnerEvent::Failed { name, error } => {
                    (NoticeLevel::Error, format!("runner {name}: {error}"))
                }
            };
            if tx.send(AppEvent::Notice(level, msg)).is_err() {
                break;
            }
        }
    });
}

fn forward_notices(mut notices: crate::host::Notices, tx: UnboundedSender<AppEvent>) {
    nanocode_platform::spawn_task(async move {
        while let Some(notice) = notices.next().await {
            if tx
                .send(AppEvent::Notice(NoticeLevel::Info, notice))
                .is_err()
            {
                break;
            }
        }
    });
}

fn forward_subagents(mut updates: nanocode::SubagentUpdates, tx: UnboundedSender<AppEvent>) {
    nanocode_platform::spawn_task(async move {
        while let Some(update) = updates.recv().await {
            if tx.send(AppEvent::Subagent(update)).is_err() {
                break;
            }
        }
    });
}

const fn ends_output(kind: AgentEventKind) -> bool {
    matches!(
        kind,
        AgentEventKind::AssistantMessage | AgentEventKind::ModelCallCompleted
    )
}

async fn next_agent_event(
    events: &mut Option<(u64, AgentEvents)>,
) -> Option<(u64, TimedAgentEvent)> {
    match events {
        Some((generation, events)) => events.recv_timed().await.map(|e| (*generation, e)),
        None => std::future::pending().await,
    }
}

async fn refresh_session_picker(overlay: &mut Option<Overlay>) -> bool {
    match overlay {
        Some(Overlay::Picker(PickerPurpose::Session(sessions), picker)) => {
            sessions.refresh_live(picker).await
        }
        _ => std::future::pending().await,
    }
}

fn agent_status_path<'a>(
    nodes: &BTreeMap<&str, &'a TreeNode>,
    mut node: &'a TreeNode,
) -> Option<String> {
    let mut path = Vec::new();
    for _ in 0..nodes.len() {
        path.push(match node.id.strip_prefix(SIDE_AGENT) {
            Some(id) => format!("btw-agents/{id}"),
            None => format!("agents/{}", node.id),
        });
        let Some(parent) = node.parent.as_deref().and_then(|p| nodes.get(p)) else {
            path.reverse();
            return Some(path.join("/"));
        };
        node = parent;
    }
    nanocode_trace::warn!(target: "nanocode", agent.id = %node.id, "cycle in subagent tree");
    None
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().to_owned()
}

impl App {
    pub fn session_id(&self) -> Option<String> {
        self.agent.as_ref().map(|a| a.session_id().to_owned())
    }

    pub(crate) fn spawn_event(&self, task: impl Future<Output = AppEvent> + Send + 'static) {
        let tx = self.tx.clone();
        nanocode_platform::spawn_task(async move { drop(tx.send(task.await)) });
    }

    pub(crate) fn spawn_err<E: std::fmt::Display>(
        &self,
        prefix: &'static str,
        task: impl Future<Output = std::result::Result<(), E>> + Send + 'static,
    ) {
        let tx = self.tx.clone();
        nanocode_platform::spawn_task(async move {
            if let Err(error) = task.await {
                drop(tx.send(AppEvent::Notice(
                    NoticeLevel::Error,
                    format!("{prefix}: {error}"),
                )));
            }
        });
    }

    async fn event_loop(
        &mut self,
        terminal: &mut TerminalSession,
        rx: &mut UnboundedReceiver<AppEvent>,
        instance: &mut Option<reload::Instance>,
    ) -> Result<()> {
        let mut input = EventStream::new()?;
        let mut scheduler = RenderScheduler::new(DISPLAY_FRAME, Instant::now());
        let mut metrics = crate::telemetry::FrameMetrics::new();
        let mut dirty = true;
        let mut full_at: Option<Instant> = None;
        let mut first = true;
        let mut held: Option<(u64, TimedAgentEvent)> = None;
        let apply_redraw = |redraw: Redraw,
                            metrics: &mut crate::telemetry::FrameMetrics,
                            dirty: &mut bool,
                            scheduler: &mut RenderScheduler| match redraw
        {
            Redraw::Immediate => {
                metrics.stream();
                *dirty = true;
                scheduler.request_immediate(Instant::now());
            }
            Redraw::Streaming => {
                metrics.stream();
                *dirty = true;
                scheduler.request_streaming(Instant::now());
            }
            Redraw::None => {}
        };
        while !self.quit {
            while let Some(res) = self.submissions.try_join_next() {
                if let Err(e) = res {
                    self.notice(NoticeLevel::Error, format!("prompt task failed: {e}"));
                }
            }
            metrics.wakeup();
            self.name_settled_session();
            let now = Instant::now();
            if self.autoscroll_at.is_some_and(|at| at <= now) {
                self.autoscroll_at = None;
                if self.autoscroll() {
                    self.autoscroll_at = Some(now + AUTOSCROLL_STEP);
                    dirty = true;
                    scheduler.request_immediate(now);
                }
            }
            if scheduler.is_due(now) {
                let span = metrics.frame(self.agent.as_ref().map(|a| a.session_id()));
                let _frame = span.enter();
                let frame_started = metrics.begin();
                let cpu_started = crate::telemetry::frame_cpu(&span);
                let animated = !dirty
                    && self.animating()
                    && full_at.is_some_and(|at| now < at)
                    && terminal.animate(self.spinner.frame(now)).inspect_err(|_| {
                        span.record("otel.status_code", "ERROR");
                    })?;
                if !animated {
                    terminal
                        .draw(|frame| view::draw(self, frame))
                        .inspect_err(|_| {
                            span.record("otel.status_code", "ERROR");
                        })?;
                    if first {
                        first = false;
                        drop(FIRST_FRAME.set(()));
                        *instance = Some(reload::Instance::start(self.tx.clone())?);
                    }
                    dirty = false;
                    if self.status.as_ref().is_some_and(|(_, until)| *until <= now) {
                        self.status = None;
                    }
                    let at = self
                        .clock_deadline
                        .map_or(now + LABEL_TICK, |at| at.min(now + LABEL_TICK));
                    full_at = Some(self.status.as_ref().map_or(at, |(_, until)| at.min(*until)));
                }
                crate::telemetry::record_frame_cpu(&span, cpu_started);
                metrics.presented(frame_started, &span);
                let done = Instant::now();
                scheduler.presented(done);
                if self.animating() {
                    scheduler.request_at(self.spinner.next_deadline(done));
                }
                if (self.animating() || self.panel_refresh)
                    && let Some(at) = full_at
                {
                    scheduler.request_at(at);
                }
                if let Some((_, until)) = &self.status
                    && *until > done
                {
                    scheduler.request_at(*until);
                }
            }
            if let Some((generation, event)) = held.take()
                && self.generated_event(generation, &event) != Redraw::None
            {
                apply_redraw(Redraw::Immediate, &mut metrics, &mut dirty, &mut scheduler);
            }
            if let Some(at) = self.autoscroll_at {
                scheduler.request_at(at);
            }
            let status = self.program_status();
            self.report_program_status(terminal, status)?;
            terminal.notify(PROGRAM_STATUS_APP, status, self.title())?;
            terminal.set_window_title(self.title().unwrap_or(PROGRAM_STATUS_APP))?;
            self.report_resume(terminal)?;
            let deadline = scheduler.deadline();
            nanocode_sync::select! {
                event = input.next() => {
                    match event {
                        Some(Ok(event)) => {
                            let mut pending = Some(event);
                            while let Some(event) = pending.take() {
                                let resize = matches!(event, Event::Resize(..));
                                let span = crate::telemetry::input_span(&event);
                                span.record("session.id", self.agent.as_ref().map(|a| a.session_id()));
                                let changed = span.in_scope(|| self.handle_terminal(event, terminal));
                                span.record("input.redraw", changed);
                                if changed {
                                    metrics.input(resize, &span);
                                    scheduler.request_immediate(Instant::now());
                                }
                                dirty |= changed;
                                match std::future::poll_fn(|cx| Poll::Ready(input.poll_next(cx))).await {
                                    Poll::Ready(Some(Ok(ev))) if !self.quit => pending = Some(ev),
                                    Poll::Ready(Some(Err(e))) => return Err(e.into()),
                                    _ => {}
                                }
                            }
                        }
                        Some(Err(e)) => return Err(e.into()),
                        None => break,
                    }
                }
                event = next_agent_event(&mut self.events) => {
                    let Some((generation, event)) = event else {
                        self.events = None;
                        continue;
                    };
                    if dirty && ends_output(event.event.kind) {
                        held = Some((generation, event));
                        scheduler.request_immediate(Instant::now());
                        continue;
                    }
                    let until = scheduler.next_frame_at(Instant::now());
                    let mut redraw = self.generated_event(generation, &event);
                    while !self.quit
                        && Instant::now() < until
                        && let Some((generation, event)) = self.next_buffered_event()
                    {
                        if redraw != Redraw::None && ends_output(event.event.kind) {
                            held = Some((generation, event));
                            redraw = Redraw::Immediate;
                            break;
                        }
                        redraw = redraw.max(self.generated_event(generation, &event));
                    }
                    apply_redraw(redraw, &mut metrics, &mut dirty, &mut scheduler);
                }
                event = rx.recv() => {
                    let Some(event) = event else { break };
                    let until = scheduler.next_frame_at(Instant::now());
                    let mut redraw = self.handle_app(event);
                    while !self.quit
                        && Instant::now() < until
                        && let Ok(event) = rx.try_recv()
                    {
                        redraw = redraw.max(self.handle_app(event));
                    }
                    apply_redraw(redraw, &mut metrics, &mut dirty, &mut scheduler);
                }
                changed = refresh_session_picker(&mut self.overlay) => {
                    if changed {
                        dirty = true;
                        scheduler.request_immediate(Instant::now());
                    }
                }
                () = async {
                    match deadline {
                        Some(d) => nanocode_platform::sleep_until(d).await,
                        None => std::future::pending().await,
                    }
                } => {}
            }
        }
        Ok(())
    }

    fn report_program_status(
        &self,
        terminal: &mut TerminalSession,
        status: ProgramStatus,
    ) -> io::Result<()> {
        if !terminal.supports_program_status() {
            return Ok(());
        }
        terminal.report_status_with_message(
            PROGRAM_STATUS_APP,
            status,
            self.title(),
            &self.program_status_message(status),
        )?;
        let nodes: BTreeMap<_, _> = self
            .tree
            .nodes()
            .iter()
            .map(|n| (n.id.as_str(), n))
            .collect();
        let children = nodes
            .values()
            .filter_map(|node| {
                let s = match node.status {
                    NodeStatus::Pending | NodeStatus::Running => ProgramStatus::Working,
                    NodeStatus::Idle => ProgramStatus::Idle,
                    NodeStatus::Completed => ProgramStatus::Done,
                    NodeStatus::Failed | NodeStatus::Unrecoverable => ProgramStatus::Error,
                    NodeStatus::Closed => return None,
                };
                let id = agent_status_path(&nodes, node)?;
                Some((id, ProgramStatusRecord::new(s, &node.label, &node.detail)))
            })
            .collect();
        terminal.report_status_children(children)
    }

    fn program_status_message(&self, status: ProgramStatus) -> Cow<'_, str> {
        let msg = match &self.turn {
            _ if status == ProgramStatus::Blocked(Blocker::Auth) => "Needs sign-in",
            _ if status == ProgramStatus::Blocked(Blocker::Hand) => "Waiting for a hand to connect",
            TurnState::Idle if self.starting => "connecting…",
            TurnState::Idle => match &self.unseen {
                Unseen::Done(a) | Unseen::Failed(a) => a,
                Unseen::Nothing if status == ProgramStatus::Working => "Working",
                Unseen::Nothing => "",
            },
            _ if self.interrupting => "interrupting…",
            _ if let Some(retry) = self.mapper.retry() => {
                let reason = if retry.reason.is_empty() {
                    "Request failed"
                } else {
                    &retry.reason
                };
                let a = retry.attempt;
                return Cow::Owned(match retry.attempts {
                    Some(total) => format!("{reason} (retrying · attempt {a} of {total})"),
                    None => format!("{reason} (retrying · attempt {a})"),
                });
            }
            _ if let Some(activity) = self.mapper.tool_activity() => activity,
            TurnState::External(_) => "Working (woken by a finished subagent)",
            _ => "Thinking",
        };
        Cow::Borrowed(msg)
    }

    fn report_resume(&mut self, terminal: &mut TerminalSession) -> io::Result<()> {
        let Some(token) = nanocode_sys::environment::taken(crate::RESUME_TOKEN) else {
            return Ok(());
        };
        let Some(token) = token.to_str() else {
            return Ok(());
        };
        let session = self
            .host
            .config
            .store
            .is_some()
            .then(|| self.session_id())
            .flatten();
        if session == self.resumable {
            return Ok(());
        }
        match session
            .as_deref()
            .map(resume_command)
            .transpose()?
            .flatten()
        {
            Some((argv, cwd)) => {
                terminal.report_resume(
                    token,
                    ProgramResume::Command {
                        argv: &argv,
                        cwd: &cwd,
                    },
                )?;
            }
            None => terminal.report_resume(token, ProgramResume::Clear)?,
        }
        self.resumable = session;
        Ok(())
    }

    pub(crate) fn forget_resume(&mut self, terminal: &mut TerminalSession) -> io::Result<()> {
        if self.resumable.take().is_none() {
            return Ok(());
        }
        match nanocode_sys::environment::taken(crate::RESUME_TOKEN).and_then(|t| t.to_str()) {
            Some(token) => terminal.report_resume(token, ProgramResume::Clear),
            None => Ok(()),
        }
    }

    fn program_status(&self) -> ProgramStatus {
        if self
            .google_codes
            .as_ref()
            .is_some_and(|c| c.upgrade().is_some())
            || [&self.codex_callbacks, &self.claude_callbacks]
                .into_iter()
                .flatten()
                .any(|c| c.upgrade().is_some())
        {
            return ProgramStatus::Blocked(Blocker::Auth);
        }
        if self.starting && self.host.runtime.runner_pool().awaiting_replacement() {
            return ProgramStatus::Blocked(Blocker::Hand);
        }
        if self.animating() {
            return ProgramStatus::Working;
        }
        match self.unseen {
            Unseen::Nothing => ProgramStatus::Idle,
            Unseen::Done(_) => ProgramStatus::Done,
            Unseen::Failed(_) => ProgramStatus::Error,
        }
    }

    pub(crate) fn answering(&self) -> bool {
        self.awaiting_terminal || self.animating()
    }

    fn animating(&self) -> bool {
        !matches!(self.turn, TurnState::Idle)
            || self.starting
            || !self.btw.is_empty()
            || self.panes.busy()
            || self.tree.active() > 0
    }

    pub fn notice(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.transcript.push(CellKind::Notice(level, text.into()));
    }

    pub(crate) fn trace(&mut self, text: impl Into<String>) {
        if self.theme.traces() {
            self.notice(NoticeLevel::Info, text);
        } else {
            self.flash(text);
        }
    }

    pub fn flash(&mut self, text: impl Into<String>) {
        self.status = Some((text.into(), Instant::now() + view::STATUS_VISIBLE));
    }

    pub(crate) fn confirm(&mut self, text: impl Into<String>, window: Duration) {
        self.status = Some((text.into(), Instant::now() + window));
    }

    pub(crate) fn local_id_pub(&mut self, prefix: &str) -> String {
        self.next_local += 1;
        format!("{prefix}-{}-{}", std::process::id(), self.next_local)
    }

    pub fn connect(&mut self, resume: Option<String>) {
        if resume.is_some() {
            nanocode_tui::highlight::prewarm();
        }
        self.starting = true;
        let thinking_override = self.thinking_override.take();
        let tier_override = self.tier_override.take();
        let (host, model, route, thinking, tier) = (
            self.host.clone(),
            self.model.clone(),
            self.route,
            self.thinking,
            self.tier,
        );
        let span = nanocode_trace::info_span!(target: "nanocode", "nc.session.connect", model = %model, resume = resume.is_some(), otel.status_code = nanocode_trace::field::Empty);
        let ready = nanocode_trace::Instrument::instrument(
            async move {
                let res = match resume {
                    Some(id) => open_session(&host, &id, thinking_override, tier_override).await,
                    None => {
                        async {
                            let (agent, events) = host.start(&model, thinking, route).await?;
                            apply_tier(&agent, &model, tier).await?;
                            let notice = format!("new session {}", agent.session_id());
                            Ok(Ready::fresh(
                                agent, events, model, route, thinking, tier, notice, false,
                            ))
                        }
                        .await
                    }
                };
                res.inspect_err(|_| {
                    nanocode_trace::Span::current().record("otel.status_code", "ERROR");
                })
            },
            span,
        );
        self.spawn_event(async move {
            match ready.await {
                Ok(ready) => AppEvent::AgentReady(Box::new(ready)),
                Err(error) => AppEvent::AgentFailed(error.to_string()),
            }
        });
    }

    fn handle_app(&mut self, event: AppEvent) -> Redraw {
        let _span = nanocode_trace::info_span!(target: TUI_TARGET, "nc.app_event", event.kind = event.kind(), session.id = self.agent.as_ref().map(|a| a.session_id())).entered();
        match event {
            AppEvent::Reload => self.request_reload(false),
            AppEvent::TempoLoaded => {
                if matches!(
                    self.overlay,
                    Some(Overlay::Picker(PickerPurpose::LoadingTempo, _))
                ) && let Some(tempo) = self.host.config.clients.tempo_models()
                {
                    let (picker, choices) =
                        models::model_picker(&self.model, self.route, models::Menu::Tempo(tempo));
                    self.overlay = Some(Overlay::Picker(PickerPurpose::Tempo(choices), picker));
                }
            }
            AppEvent::TurnStarted {
                generation,
                control,
            } => {
                if generation != self.generation {
                    return Redraw::None;
                }
                let since = match self.turn {
                    TurnState::Starting(since) => since,
                    _ => Instant::now(),
                };
                self.turn = TurnState::Running { control, since };
                self.flush_pending_steers();
            }
            AppEvent::Files(files) => self.files_loaded(files),
            AppEvent::RexPanes(panes) => self.rex_panes_loaded(panes),
            AppEvent::ShellOutput { index, bytes } => {
                self.shell_output(index, &bytes);
                return Redraw::Streaming;
            }
            AppEvent::ShellDone { index, result } => self.shell_done(index, result),
            AppEvent::ImagePasted(Ok(path)) => self.attach(path),
            AppEvent::ImagePasted(Err(e)) => self.flash(format!("image paste failed: {e}")),
            AppEvent::RoutedTurn {
                generation,
                id,
                control,
            } => {
                if generation != self.generation {
                    return Redraw::None;
                }
                self.queue.convert(&id, QueueKind::FollowUp);
                self.queue.set_state(&id, QueueState::Sent);
                self.resuming = false;
                self.mapper.begin_turn();
                self.turn = TurnState::Running {
                    control,
                    since: Instant::now(),
                };
                self.flush_pending_steers();
            }
            AppEvent::TurnFinished { generation, result } => {
                if generation != self.generation {
                    return Redraw::None;
                }
                self.turn = TurnState::Idle;
                self.boundary = result
                    .as_ref()
                    .ok()
                    .filter(|r| r.boundary().is_some())
                    .map(|r| crate::rewind::Before::Turn(r.clone()));
                self.unseen = match (&result, self.interrupting) {
                    (_, true) => Unseen::Nothing,
                    (Ok(r), false) => Unseen::Done(first_line(r.final_message())),
                    (Err(e), false) => Unseen::Failed(first_line(e)),
                };
                if std::mem::take(&mut self.resuming) && result.is_err() && !self.interrupting {
                    self.hold_after_failed_resume();
                }
                match result {
                    Err(error) if !self.mapper.reported() => {
                        self.transcript.finish_running_tools(ToolStatus::Failed);
                        if !self.transcript.has_notice_since(
                            self.mapper.turn_start(),
                            NoticeLevel::Error,
                            &error,
                        ) {
                            self.notice(NoticeLevel::Error, error);
                        }
                        self.settle_turn();
                    }
                    _ if self.mapper.reported() => self.settle_turn(),
                    _ => self.awaiting_terminal = true,
                }
            }
            AppEvent::PromptFailed {
                generation,
                error,
                text,
            } => {
                if generation != self.generation {
                    return Redraw::None;
                }
                self.turn = TurnState::Idle;
                self.resuming = false;
                let steers = self.queue.drain_kind(QueueKind::Steer);
                self.remove_sent_prompt();
                self.restore_prompt(&error, text, steers);
            }
            AppEvent::PromptBlocked {
                generation,
                error,
                durable,
                claimed,
                blocked,
            } => {
                if generation != self.generation {
                    return Redraw::None;
                }
                self.turn = TurnState::Idle;
                self.resuming = false;
                self.remove_sent_prompt();
                if claimed {
                    self.after_turn();
                } else {
                    self.recover(error, durable, blocked);
                }
            }
            AppEvent::OwnerMoved { generation } => {
                if generation != self.generation || self.moved {
                    return Redraw::None;
                }
                self.moved = true;
                self.hold_queue = true;
                self.notice(NoticeLevel::Warning, OWNER_MOVED);
            }
            AppEvent::Recovered {
                generation,
                result,
                error,
                durable,
                blocked,
            } => {
                if generation != self.generation {
                    return Redraw::None;
                }
                match result {
                    Ok(pending) if pending.first().is_some_and(|t| t.id != blocked.id) => {
                        if matches!(self.turn, TurnState::Idle) {
                            self.resume_pending(pending, Some((blocked, durable)));
                        } else {
                            self.hold(blocked, durable);
                        }
                    }
                    Ok(_) => {
                        self.restore_prompt(&error, (!durable).then_some(blocked.text), Vec::new())
                    }
                    Err(load) => {
                        self.notice(
                            NoticeLevel::Error,
                            format!("could not load interrupted turns: {load}"),
                        );
                        self.restore_prompt(&error, (!durable).then_some(blocked.text), Vec::new());
                    }
                }
            }
            AppEvent::SteerSent { id, result } => match result {
                Ok(()) => {
                    self.queue.set_state(&id, QueueState::Sent);
                }
                Err(error) => {
                    if self.queue.convert(&id, QueueKind::FollowUp) {
                        self.flash(format!("steer not admitted ({error}); queued as follow-up"));
                    }
                    if matches!(self.turn, TurnState::Idle) {
                        self.after_turn();
                    }
                }
            },
            AppEvent::AgentReady(ready) => {
                self.ready(*ready);
                if let Some(path) = self.reload_file.take() {
                    let tx = self.tx.clone();
                    nanocode_platform::spawn_task(async move {
                        if let Err(e) = nanocode_executor::fs::remove_file(&path).await {
                            drop(tx.send(AppEvent::Notice(
                                NoticeLevel::Error,
                                format!("could not remove {}: {e}", path.display()),
                            )));
                        }
                    });
                }
            }
            AppEvent::AgentFailed(error) => {
                self.starting = false;
                self.notice(
                    NoticeLevel::Error,
                    format!("failed to start agent: {error}"),
                );
            }
            AppEvent::RexResume {
                generation,
                session_id,
                result,
            } => {
                return self.rex_resume(generation, session_id, result);
            }
            AppEvent::Sessions(result) => match result {
                Ok(sessions) if sessions.is_empty() => {
                    self.flash("no saved sessions for this workspace");
                    if self.agent.is_none() && !self.starting {
                        self.connect(None);
                    }
                }
                Ok(sessions) => {
                    let (sessions, picker) = crate::sessions::picker(sessions);
                    self.overlay = Some(Overlay::Picker(PickerPurpose::Session(sessions), picker));
                }
                Err(error) => {
                    self.notice(
                        NoticeLevel::Error,
                        format!("failed to list sessions: {error}"),
                    );
                    if self.agent.is_none() && !self.starting {
                        self.connect(None);
                    }
                }
            },
            AppEvent::Btw { id, update } => {
                self.btw_update(id, update);
                return Redraw::Streaming;
            }
            AppEvent::Side { pane, update } => return self.side_update(pane, update),
            AppEvent::Subagent(update) => return self.subagent(update),
            AppEvent::RunnerListening(Ok(server)) => {
                self.notice(NoticeLevel::Info, crate::host::listener_notice(&server));
                self.sync_listeners();
            }
            AppEvent::RunnerListening(Err(error)) => self.notice(NoticeLevel::Error, error),
            AppEvent::ListenersRestored {
                session,
                saved,
                opened,
                failures,
            } => {
                let Some(agent) = self.agent.clone().filter(|a| a.session_id() == session) else {
                    return Redraw::None;
                };
                for server in &opened {
                    self.notice(
                        NoticeLevel::Info,
                        format!("reopened runner listener {}", server.endpoint()),
                    );
                }
                if !failures.is_empty() {
                    let text = format!(
                        "The runner listener this session opened is gone and was not reopened: {}. Hands dialing it cannot reattach until runners listen is called again.",
                        failures.join("; ")
                    );
                    self.notice(NoticeLevel::Error, text.clone());
                    self.spawn_err(
                        "could not tell the session its runner listener is gone",
                        async move { agent.append_developer_message(text).await.map(drop) },
                    );
                }
                self.listeners = Some((session, saved));
                self.sync_listeners();
            }
            AppEvent::SyncListeners => {
                self.sync_listeners();
                return Redraw::None;
            }
            AppEvent::Notice(level, text) => self.notice(level, text),
            AppEvent::Compacted { since } => {
                if !self.transcript.has_notice_since(
                    since,
                    NoticeLevel::Info,
                    crate::events::COMPACTED,
                ) {
                    self.notice(NoticeLevel::Info, crate::events::COMPACTED);
                }
            }
            AppEvent::FocusReady(ready) => self.focus_ready(*ready),
            AppEvent::Title { session, update } => self.title_update(&session, update),
            AppEvent::AgentStopped { root, id, result } => {
                if let Some(scope) = self.scope_of(&root) {
                    self.agent_stopped(scope, id, result);
                }
            }
            AppEvent::AgentDirectory { root, result } => {
                if self.session_id().as_deref() == Some(root.as_str()) {
                    self.agent_directory(result);
                }
            }
            AppEvent::AgentsListed { root, result } => {
                if self.session_id().as_deref() == Some(root.as_str()) {
                    match result {
                        Ok(text) => self.notice(NoticeLevel::Info, text),
                        Err(e) => {
                            self.notice(NoticeLevel::Error, format!("listing subagents: {e}"))
                        }
                    }
                }
            }
            AppEvent::Applied(result) => {
                self.starting = false;
                match result {
                    Ok((model, thinking, tier, notice)) => {
                        self.model = model;
                        self.thinking = thinking;
                        self.tier = tier;
                        self.trace(notice);
                    }
                    Err(e) => self.notice(NoticeLevel::Error, format!("failed to switch: {e}")),
                }
                self.after_turn();
            }
            AppEvent::HostEditFinished { id, outcome } => self.finish_host_edit(id, outcome),
        }
        Redraw::Immediate
    }

    fn rex_resume(
        &mut self,
        generation: u64,
        session_id: String,
        result: std::result::Result<Option<String>, crate::rex::Error>,
    ) -> Redraw {
        if generation != self.generation {
            return Redraw::None;
        }
        self.starting = false;
        match result {
            Ok(Some(window)) => {
                self.notice(NoticeLevel::Info, format!("focused Rex tab {window:?}"));
                self.after_turn();
            }
            Ok(None) => self.resume_here(session_id),
            Err(error) => {
                self.notice(NoticeLevel::Error, error.to_string());
                self.after_turn();
            }
        }
        Redraw::Immediate
    }

    fn ready(&mut self, ready: Ready) {
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        nanocode_sys::entry::release_file_pages();
        self.starting = false;
        self.moved = false;
        self.generation += 1;
        let same_session = self
            .agent
            .as_ref()
            .is_some_and(|a| a.session_id() == ready.agent.session_id());
        if !ready.reset_transcript && self.agent.is_some() && !same_session {
            self.tree = AgentTree::default();
            self.reset_focus();
        }
        let has_content = ready.history.as_ref().is_some_and(|h| !h.is_empty())
            || !ready.prompts.is_empty()
            || !ready.pending.is_empty();
        if !same_session {
            self.mapper.reset_usage();
            self.rewinds.clear();
            self.unseen = Unseen::Nothing;
            self.boundary = (!has_content).then_some(crate::rewind::Before::Start);
        }
        if ready.reset_transcript {
            self.transcript.clear();
            self.mapper.reset();
            self.tree = AgentTree::default();
            self.reset_focus();
            if self.panes.side.is_some() {
                self.close_side();
            }
        }
        self.session_started = has_content;
        match ready.history {
            Some(history) if !history.is_empty() => {
                crate::sessions::replay(&mut self.transcript, history)
            }
            _ => {
                for prompt in &ready.prompts {
                    self.transcript.push(CellKind::User(prompt.clone()));
                }
            }
        }
        if std::mem::take(&mut self.reloaded) {
            self.transcript.skip_scrollback();
        }
        self.model = ready.model;
        self.route = ready.route;
        self.thinking = ready.thinking;
        self.tier = ready.tier;
        self.turn = TurnState::Idle;
        self.awaiting_terminal = false;
        self.events = Some((self.generation, ready.events));
        self.read_title(&ready.agent, ready.prompts.first());
        self.agent = Some(ready.agent);
        if let Some(side) = self.reload_side.take() {
            self.restore_side(side);
        }
        self.refresh_agents();
        self.restore_listeners();
        self.trace(ready.notice);
        let unavailable = self.host.runtime.computer_use_unavailable();
        if unavailable.is_some() && unavailable != self.computer_use_notice {
            self.computer_use_notice.clone_from(&unavailable);
            if let Some(reason) = unavailable {
                self.notice(
                    NoticeLevel::Warning,
                    format!("computer use unavailable, continuing without it: {reason}"),
                );
            }
        }
        if !ready.pending.is_empty() {
            self.resume_pending(ready.pending, None);
            return;
        }
        self.after_turn();
    }

    fn resume_pending(&mut self, pending: Vec<PendingTurn>, blocked: Option<(PendingTurn, bool)>) {
        let Some(agent) = self.agent.clone() else {
            return;
        };
        let resumed: HashSet<_> = pending.iter().map(|t| t.id.clone()).collect();
        let mut pending = pending.into_iter();
        let Some(first) = pending.next() else {
            return;
        };
        let queued: Vec<_> = self
            .queue
            .drain_kind(QueueKind::FollowUp)
            .into_iter()
            .filter(|i| !resumed.contains(&i.id))
            .collect();
        for turn in pending {
            self.hold(turn, true);
        }
        if let Some((blocked, durable)) = blocked.filter(|(b, _)| !resumed.contains(&b.id)) {
            self.hold(blocked, durable);
        }
        for item in queued {
            self.queue.push(item);
        }
        self.resumes.remove(&first.id);
        if first.shown {
            self.mapper.replayed_prompt(first.id.clone());
        }
        self.notice(NoticeLevel::Info, "continuing the interrupted turn…");
        self.launch_turn(agent, first.id, first.text, first.prompt, true);
    }

    fn hold(&mut self, turn: PendingTurn, durable: bool) {
        self.queue.push(QueuedPrompt {
            id: turn.id.clone(),
            kind: QueueKind::FollowUp,
            state: QueueState::Pending,
            text: turn.text,
        });
        self.resumes.insert(turn.id, (turn.prompt, durable));
    }

    fn recover(&mut self, error: String, durable: bool, blocked: PendingTurn) {
        let (Some(store), Some(session_id)) = (self.host.config.store.clone(), self.session_id())
        else {
            self.restore_prompt(&error, (!durable).then_some(blocked.text), Vec::new());
            return;
        };
        let generation = self.generation;
        self.spawn_event(async move {
            let result = match store.turns(&session_id).await {
                Ok(turns) => pending_turns(&turns, None).map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            AppEvent::Recovered {
                generation,
                result,
                error,
                durable,
                blocked,
            }
        });
    }

    fn hold_after_failed_resume(&mut self) {
        self.hold_queue = true;
        self.flash("the resumed turn did not finish · queued prompts wait for your next message");
    }

    fn remove_sent_prompt(&mut self) {
        if let Some(id) = self
            .queue
            .items()
            .iter()
            .find(|i| i.state == QueueState::Sent)
            .map(|i| i.id.clone())
        {
            self.queue.remove(&id);
        }
    }

    fn drop_queued(&mut self, id: &str) {
        self.queue.remove(id);
        self.resumes.remove(id);
        self.attachments_by_id.remove(id);
    }

    fn restore_prompt(&mut self, error: &str, text: Option<String>, steers: Vec<QueuedPrompt>) {
        self.notice(NoticeLevel::Error, format!("prompt failed: {error}"));
        for steer in &steers {
            if let Some(a) = self.attachments_by_id.remove(&steer.id) {
                self.attachments.extend(a);
            }
        }
        if text.is_none() {
            self.hold_after_failed_resume();
        }
        let mut restored: Vec<_> = text
            .into_iter()
            .chain(steers.into_iter().map(|s| s.text))
            .collect();
        if restored.is_empty() {
            return;
        }
        if !self.composer.is_empty() {
            restored.push(self.composer.text().to_owned());
        }
        self.composer.set_text(restored.join("\n\n"));
    }

    fn next_buffered_event(&mut self) -> Option<(u64, TimedAgentEvent)> {
        let (generation, events) = self.events.as_mut()?;
        events.try_recv_timed().map(|e| (*generation, e))
    }

    fn generated_event(&mut self, generation: u64, event: &TimedAgentEvent) -> Redraw {
        self.slash.stream_events += 1;
        if generation == self.generation {
            self.agent_event(
                &event.event,
                event.delta.as_ref().map(SharedTextDelta::borrowed),
            )
        } else {
            Redraw::None
        }
    }

    fn agent_event(&mut self, event: &AgentEvent, delta: Option<TextDeltaRef<'_>>) -> Redraw {
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        if event.kind == AgentEventKind::ModelCallStarted {
            crate::model_call_started();
        }
        self.spans
            .event(event, self.agent.as_ref().map(Agent::session_id));
        if event.kind == AgentEventKind::ToolCall {
            self.mapper
                .set_runners(crate::events::runner_routes(&self.host.runtime));
        }
        if event.kind == AgentEventKind::ToolResult {
            self.sync_listeners();
            if crate::nvim::server().is_some() && may_mutate_files(event) {
                crate::nvim::checktime();
            }
        }
        let mapped = self.mapper.apply(&mut self.transcript, event, delta);
        let shown = self.focus.and_then(|id| self.views.get(&id)).is_none();
        let redraw = if mapped.accepted.is_some()
            || matches!(
                event.kind,
                AgentEventKind::RunStarted | AgentEventKind::AssistantMessage
            )
            || event.kind.is_terminal()
        {
            Redraw::Immediate
        } else if mapped.changed && shown {
            Redraw::Streaming
        } else {
            Redraw::None
        };
        if event.kind == AgentEventKind::RunStarted
            && matches!(self.turn, TurnState::Idle)
            && !self.starting
        {
            self.turn = TurnState::External(Instant::now());
        }
        if event.kind.is_terminal() && matches!(self.turn, TurnState::External(_)) {
            self.turn = TurnState::Idle;
            drop(self.mapper.take_undelivered());
            self.settle_turn();
        }
        if mapped.accepted.is_some() {
            self.session_started = true;
        }
        if event.kind.is_terminal()
            && self.awaiting_terminal
            && matches!(self.turn, TurnState::Idle)
        {
            self.settle_turn();
        }
        let found = match mapped.accepted {
            Some(Accepted::Steer { id, text }) => id
                .filter(|id| self.queue.items().iter().any(|i| i.id == *id))
                .or_else(|| {
                    self.queue
                        .items()
                        .iter()
                        .find(|i| i.kind == QueueKind::Steer && i.text == text)
                        .map(|i| i.id.clone())
                }),
            Some(Accepted::Prompt { request_id }) => request_id
                .filter(|id| self.queue.items().iter().any(|i| i.id == *id))
                .or_else(|| {
                    self.queue
                        .items()
                        .iter()
                        .find(|i| i.kind == QueueKind::FollowUp && i.state == QueueState::Sent)
                        .map(|i| i.id.clone())
                }),
            None => None,
        };
        if let Some(id) = found {
            self.drop_queued(&id);
        }
        redraw
    }

    fn settle_turn(&mut self) {
        if self.quit {
            return;
        }
        self.awaiting_terminal = false;
        let unaccepted: Vec<_> = self
            .queue
            .items()
            .iter()
            .filter(|i| i.kind == QueueKind::Steer && i.state == QueueState::Sent)
            .map(|i| i.id.clone())
            .collect();
        for id in unaccepted {
            self.queue.convert(&id, QueueKind::FollowUp);
        }
        let mut undelivered = self.mapper.take_undelivered();
        if !undelivered.is_empty() {
            self.notice(
                NoticeLevel::Warning,
                "steer not delivered before the turn ended · restored to the prompt",
            );
            if !self.composer.is_empty() {
                undelivered.push(self.composer.text().to_owned());
            }
            self.composer.set_text(undelivered.join("\n\n"));
        }
        self.after_turn();
    }

    fn restore_listeners(&mut self) {
        let Some(session) = self.session_id() else {
            return;
        };
        if self.host.config.store.is_none()
            || self
                .listeners
                .as_ref()
                .is_some_and(|(cur, _)| *cur == session)
        {
            return;
        }
        self.listeners = None;
        self.spawn_event(restore_listeners_task(
            self.host.runtime.clone(),
            self.home.clone(),
            session,
        ));
    }

    fn sync_listeners(&mut self) {
        let Some((session, saved)) = &mut self.listeners else {
            return;
        };
        let current = listeners_of_session(&self.host.runtime.runner_servers(), session);
        if current != *saved {
            saved.clone_from(&current);
            drop(
                self.listener_writes
                    .send((listener_path(&self.home, session), current)),
            );
        }
    }

    fn after_turn(&mut self) {
        self.sync_listeners();
        if self.quit || !matches!(self.turn, TurnState::Idle) || self.agent.is_none() {
            return;
        }
        if (self.interrupting || self.esc_armed.take().is_some()) && self.quit_armed.is_none() {
            self.status = None;
        }
        self.interrupting = false;
        if let Some((model, thinking, tier, route)) = self.pending_switch.take() {
            self.switch(model, thinking, tier, route);
            return;
        }
        if self.hold_queue
            || self
                .queue
                .items()
                .iter()
                .any(|i| i.state == QueueState::Sent && i.kind == QueueKind::FollowUp)
        {
            return;
        }
        let Some(id) = self
            .queue
            .items()
            .iter()
            .find(|i| i.kind == QueueKind::FollowUp || i.state == QueueState::Pending)
            .map(|i| i.id.clone())
        else {
            return;
        };
        let Some(item) = self.queue.remove(&id) else {
            return;
        };
        if let Some((prompt, durable)) = self.resumes.remove(&id) {
            if let Some(agent) = self.agent.clone() {
                self.launch_turn(agent, id, item.text, prompt, durable);
            }
            return;
        }
        let mut text = item.text;
        let mut attachments = self.attachments_by_id.remove(&id).unwrap_or_default();
        for steer in self.queue.drain_kind(QueueKind::Steer) {
            text.push_str("\n\n");
            text.push_str(&steer.text);
            attachments.extend(self.attachments_by_id.remove(&steer.id).unwrap_or_default());
        }
        self.next_attachments = attachments;
        self.start_turn(text);
    }

    pub(crate) fn start_turn(&mut self, text: String) {
        let _span = self.action_span("start_turn");
        let attachments = std::mem::take(&mut self.next_attachments);
        let Some(agent) = self.agent.clone() else {
            let id = self.enqueue(QueueKind::FollowUp, text);
            self.attachments_by_id.insert(id, attachments);
            return;
        };
        let id = nanocode::platform::uuid_v7().to_string();
        let sent = crate::extras::prompt_for(&text, &attachments);
        self.launch_turn(agent, id, text, sent, false);
    }

    fn prepare_turn(&self) {
        nanocode_tui::highlight::prewarm();
        if let Some(agent) = self.agent.clone() {
            nanocode_platform::spawn_task(async move { drop(agent.preconnect().await) });
        }
    }

    fn launch_turn(&mut self, agent: Agent, id: String, text: String, sent: Prompt, durable: bool) {
        nanocode_tui::highlight::prewarm();
        self.name_session(&agent, &text);
        if let Some(before) = self.boundary.take().filter(|_| !durable) {
            self.rewinds.push(crate::rewind::Rewind {
                text: text.clone(),
                before,
            });
        }
        self.resuming = durable;
        self.resumes.insert(id.clone(), (sent.clone(), durable));
        self.queue.push(QueuedPrompt {
            id: id.clone(),
            kind: QueueKind::FollowUp,
            state: QueueState::Sent,
            text: text.clone(),
        });
        self.turn = TurnState::Starting(Instant::now());
        self.mapper.begin_turn();
        self.mapper.mark_turn_start(self.transcript.len());
        self.transcript.scroll_to_bottom();
        let generation = self.generation;
        let tx = self.tx.clone();
        let span = self.spans.begin(&id, Some(agent.session_id()));
        let task = nanocode_trace::Instrument::instrument(
            async move {
                let sent = crate::extras::attach_rex_prompt(sent, &tx).await;
                let request = PromptRequest::new(sent.clone()).request_id(id.clone());
                match agent.prompt(request).await {
                    Ok(turn) => {
                        let ack = agent.acknowledge().await;
                        drop(tx.send(AppEvent::TurnStarted {
                            generation,
                            control: turn.control(),
                        }));
                        let result = match ack {
                            Ok(()) => turn.result().await,
                            Err(e) => Err(e),
                        }
                        .map_err(|e| {
                            report_owner_moved(&tx, generation, &e);
                            e.to_string()
                        });
                        drop(tx.send(AppEvent::TurnFinished { generation, result }));
                    }
                    Err(e)
                        if e.execution_policy_disposition()
                            == Some(ExecutionPolicyDisposition::Retry) =>
                    {
                        drop(tx.send(AppEvent::PromptBlocked {
                            generation,
                            error: e.to_string(),
                            durable,
                            claimed: durable && operation_active(&e),
                            blocked: PendingTurn {
                                id,
                                text,
                                prompt: sent,
                                shown: false,
                            },
                        }));
                    }
                    Err(e) => {
                        report_owner_moved(&tx, generation, &e);
                        drop(tx.send(AppEvent::PromptFailed {
                            generation,
                            error: e.to_string(),
                            text: (!durable).then_some(text),
                        }));
                    }
                }
            },
            span,
        );
        nanocode_platform::spawn_joined(&mut self.submissions, task);
    }

    fn enqueue(&mut self, kind: QueueKind, text: String) -> String {
        let (action, prefix) = match kind {
            QueueKind::FollowUp => ("enqueue_follow_up", "follow"),
            QueueKind::Steer => ("enqueue_steer", "steer"),
        };
        let _span = self.action_span(action);
        let id = self.local_id_pub(prefix);
        self.queue.push(QueuedPrompt {
            id: id.clone(),
            kind,
            state: QueueState::Pending,
            text,
        });
        id
    }

    fn take_pending_steers(&mut self) -> Vec<(String, Prompt)> {
        let pending: Vec<_> = self
            .queue
            .items()
            .iter()
            .filter(|i| i.kind == QueueKind::Steer && i.state == QueueState::Pending)
            .map(|i| (i.id.clone(), i.text.clone()))
            .collect();
        pending
            .into_iter()
            .map(|(id, text)| {
                self.queue.set_state(&id, QueueState::Sent);
                let prompt = self
                    .resumes
                    .get(&id)
                    .map(|(p, _)| p.clone())
                    .unwrap_or_else(|| {
                        crate::extras::prompt_for(
                            &text,
                            self.attachments_by_id.get(&id).map_or(&[], Vec::as_slice),
                        )
                    });
                (id, prompt)
            })
            .collect()
    }

    fn flush_pending_steers(&mut self) {
        let _span = self.action_span("flush_pending_steers");
        if self.quit {
            return;
        }
        let external = matches!(self.turn, TurnState::External(_));
        let control = control_of(&self.turn);
        let agent = self.agent.clone();
        if (!external && control.is_none()) || (external && agent.is_none()) {
            return;
        }
        let generation = self.generation;
        for (id, prompt) in self.take_pending_steers() {
            let tx = self.tx.clone();
            if external {
                let agent = agent.clone().unwrap();
                nanocode_platform::spawn_joined(&mut self.submissions, async move {
                    let prompt = crate::extras::attach_rex_prompt(prompt, &tx).await;
                    match agent.route_prompt(prompt).await {
                        Ok(PromptRoute::Steered) => {
                            drop(tx.send(AppEvent::SteerSent { id, result: Ok(()) }))
                        }
                        Ok(PromptRoute::Started(turn)) => {
                            drop(tx.send(AppEvent::RoutedTurn {
                                generation,
                                id,
                                control: turn.control(),
                            }));
                            let result = turn.result().await.map_err(|e| {
                                report_owner_moved(&tx, generation, &e);
                                e.to_string()
                            });
                            drop(tx.send(AppEvent::TurnFinished { generation, result }));
                        }
                        Err(e) => {
                            report_owner_moved(&tx, generation, &e);
                            drop(tx.send(AppEvent::SteerSent {
                                id,
                                result: Err(e.to_string()),
                            }));
                        }
                    }
                });
            } else if let Some(control) = control.clone() {
                nanocode_platform::spawn_joined(&mut self.submissions, async move {
                    let prompt = crate::extras::attach_rex_prompt(prompt, &tx).await;
                    let result = control
                        .steer_with_id(id.clone(), prompt)
                        .await
                        .map_err(|e| {
                            report_owner_moved(&tx, generation, &e);
                            e.to_string()
                        });
                    drop(tx.send(AppEvent::SteerSent { id, result }));
                });
            }
        }
    }

    fn interrupt(&mut self) {
        let _span = self.action_span("interrupt");
        let shells = self.shells_running();
        self.interrupt_shells();
        if matches!(self.turn, TurnState::External(_)) {
            let Some(agent) = self.agent.clone() else {
                return;
            };
            self.interrupting = true;
            let tx = self.tx.clone();
            nanocode_platform::spawn_task(async move {
                match agent.cancel_active_turn().await {
                    Ok(()) | Err(nanocode::NanocodeError::TurnNotCancellable) => {}
                    Err(e) => drop(tx.send(AppEvent::Notice(
                        NoticeLevel::Error,
                        format!("interrupt failed: {e}"),
                    ))),
                }
            });
            return;
        }
        let Some(control) = control_of(&self.turn) else {
            if matches!(self.turn, TurnState::Starting(_)) && !shells {
                self.flash("turn is starting; press esc again once it runs");
            }
            return;
        };
        let cancel = control.clone();
        self.spawn_err("interrupt failed", async move { cancel.cancel().await });
        let items: Vec<_> = self
            .queue
            .items()
            .iter()
            .filter(|i| !(i.kind == QueueKind::FollowUp && i.state == QueueState::Sent))
            .map(|i| (i.id.clone(), i.kind, i.state, i.text.clone()))
            .collect();
        let mut restored = Vec::with_capacity(items.len());
        for (id, kind, state, text) in items {
            if kind == QueueKind::Steer && state == QueueState::Sent {
                let c = control.clone();
                let wid = id.clone();
                nanocode_platform::spawn_task(async move { drop(c.withdraw_steer(wid).await) });
            }
            self.queue.remove(&id);
            if let Some(a) = self.attachments_by_id.remove(&id) {
                self.attachments.extend(a);
            }
            restored.push(text);
        }
        if !restored.is_empty() {
            if !self.composer.is_empty() {
                restored.push(self.composer.text().to_owned());
            }
            self.composer.set_text(restored.join("\n\n"));
        }
        self.interrupting = true;
    }

    fn handle_terminal(&mut self, event: Event, terminal: &mut TerminalSession) -> bool {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                self.unseen = Unseen::Nothing;
                self.handle_key(key, terminal);
                if let Some((text, copied)) = self.pending_copy.take() {
                    match terminal.copy(&text) {
                        Ok(()) => self.flash(copied),
                        Err(e) => self.flash(format!("copy failed: {e}")),
                    }
                }
                self.terminal_request(terminal);
                if std::mem::take(&mut self.toggle_mouse) {
                    let enabled = !terminal.mouse_capture();
                    drop(terminal.set_mouse_capture(enabled));
                    self.flash(if enabled {
                        "mouse scrolling and drag-to-copy on"
                    } else {
                        "mouse scrolling off (native selection)"
                    });
                }
                true
            }
            Event::Paste(text) => {
                if self.overlay.is_none() && self.composer.is_empty() {
                    self.prepare_turn();
                }
                if let Some(Overlay::Picker(_, picker)) = &mut self.overlay {
                    for ch in text.chars().filter(|c| !c.is_control()) {
                        picker.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
                    }
                } else if let Some(path) =
                    crate::extras::image_path(&text, &self.host.config.workspace)
                {
                    self.attach(path);
                } else {
                    self.composer.paste(&text);
                    self.update_finder();
                }
                true
            }
            Event::Mouse(mouse) => {
                if let Some(changed) = self.transcript_mouse(mouse, terminal) {
                    return changed;
                }
                let selected = match terminal.select(mouse) {
                    SelectionEvent::Ignored => false,
                    SelectionEvent::Changed => true,
                    SelectionEvent::Copied(_) => {
                        self.flash("copied the selection to the clipboard");
                        true
                    }
                    SelectionEvent::Failed(e) => {
                        self.flash(format!("copy failed: {e}"));
                        true
                    }
                };
                let handled = match mouse.kind {
                    MouseEventKind::Down(_) => self.click_pane(mouse.column, mouse.row),
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                        let t = self.transcript_at(mouse.column, mouse.row);
                        let prev = t.scroll_offset();
                        if mouse.kind == MouseEventKind::ScrollUp {
                            t.scroll_up(3);
                        } else {
                            t.scroll_down(3);
                        }
                        t.scroll_offset() != prev
                    }
                    _ => false,
                };
                selected || handled
            }
            Event::Resize(..) => {
                self.slash.resizes += 1;
                true
            }
            Event::FocusGained | Event::FocusLost => {
                terminal.set_focused(event == Event::FocusGained);
                false
            }
            Event::ColorScheme(scheme) => {
                let changed = self.theme.set_system_scheme(scheme);
                if changed {
                    self.transcript.invalidate();
                }
                changed
            }
            _ => false,
        }
    }

    fn transcript_mouse(
        &mut self,
        mouse: MouseEvent,
        terminal: &mut TerminalSession,
    ) -> Option<bool> {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if self.overlay.is_none() => {
                let side = self.pane_at(mouse.column, mouse.row)?;
                if let Some(prev) = self.dragging.take() {
                    self.pane_transcript(prev).select_cancel();
                }
                self.click_pane(mouse.column, mouse.row);
                if self
                    .pane_transcript(side)
                    .select_start(mouse.column, mouse.row)
                {
                    self.dragging = Some(side);
                }
                Some(true)
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let side = self.dragging?;
                let t = self.pane_transcript(side);
                let changed = t.select_to(mouse.row);
                if t.autoscrolling() && self.autoscroll_at.is_none() {
                    self.autoscroll_at = Some(Instant::now() + AUTOSCROLL_STEP);
                }
                Some(changed)
            }
            MouseEventKind::Up(_) => {
                let side = self.dragging.take()?;
                self.autoscroll_at = None;
                let t = self.pane_transcript(side);
                let selected = t.select_end();
                let link = selected
                    .is_none()
                    .then(|| t.link_at(mouse.column, mouse.row))
                    .flatten();
                if let Some(text) = selected {
                    match terminal.copy(&text) {
                        Ok(()) => {
                            self.flash(format!("copied {} transcript lines", text.lines().count()))
                        }
                        Err(e) => self.flash(format!("copy failed: {e}")),
                    }
                }
                if let Some(url) = link {
                    self.flash(if crate::extras::open_url(&url) {
                        format!("opened {url}")
                    } else {
                        format!("could not open {url}")
                    });
                }
                Some(true)
            }
            MouseEventKind::Moved => {
                let side = self.dragging.take()?;
                self.autoscroll_at = None;
                self.pane_transcript(side).select_cancel();
                Some(true)
            }
            _ => None,
        }
    }

    fn autoscroll(&mut self) -> bool {
        self.dragging
            .is_some_and(|side| self.pane_transcript(side).autoscroll())
    }

    fn handle_key(&mut self, key: KeyEvent, terminal: &mut TerminalSession) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);
        if !(control && key.code == KeyCode::Char('c')) && self.quit_armed.take().is_some() {
            self.status = None;
        }
        if control && key.code == KeyCode::Char('z') {
            self.esc_armed = None;
            self.suspend();
            return;
        }
        if self.overlay.is_some() {
            self.overlay_key(key);
            return;
        }
        if self.composer.is_empty() && matches!(key.code, KeyCode::Char(_)) && !control && !alt {
            self.prepare_turn();
        }
        let busy = !matches!(self.turn, TurnState::Idle) || self.shells_running();
        if key.code != KeyCode::Esc {
            self.esc_armed = None;
        }
        if let Some(finder) = &mut self.finder {
            match key.code {
                KeyCode::Up | KeyCode::Char('k')
                    if key.code == KeyCode::Up || key.modifiers == KeyModifiers::CONTROL =>
                {
                    finder.finder.select_previous();
                    return;
                }
                KeyCode::Down | KeyCode::Char('j')
                    if key.code == KeyCode::Down || key.modifiers == KeyModifiers::CONTROL =>
                {
                    finder.finder.select_next();
                    return;
                }
                KeyCode::Tab | KeyCode::Enter if key.modifiers.is_empty() => {
                    if self.accept_finder(key.code == KeyCode::Tab) || key.code == KeyCode::Tab {
                        return;
                    }
                }
                KeyCode::Esc => {
                    self.dismiss_finder();
                    return;
                }
                _ => {}
            }
        }
        if self.command_popup_key(key) {
            return;
        }
        let vim_normal = self.composer.vim_normal();
        if self.composer.vim_captures_escape()
            && (key.code == KeyCode::Esc || (control && key.code == KeyCode::Char('[')))
        {
            self.composer.handle_key(key);
            self.update_finder();
            return;
        }
        if vim_normal && control {
            match key.code {
                KeyCode::Char('u') => {
                    let t = self.active_transcript();
                    t.scroll_up((t.page() / 2).max(1));
                    return;
                }
                KeyCode::Char('d') => {
                    let t = self.active_transcript();
                    t.scroll_down((t.page() / 2).max(1));
                    return;
                }
                KeyCode::Char('r') => {
                    self.composer.handle_key(key);
                    self.update_finder();
                    return;
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Char('c')
                if control && self.panes.side_active() && self.composer.is_empty() =>
            {
                self.side_ctrl_c();
            }
            KeyCode::Char('c') if control && self.active_transcript().expanded() => {
                self.close_full_detail();
            }
            KeyCode::Char('c') if control => self.ctrl_c(busy),
            KeyCode::Char('d') if control && !vim_normal && self.composer.is_empty() && !busy => {
                self.quit = true;
            }
            KeyCode::Char('z') if alt => self.restore_draft(),
            KeyCode::Esc if self.composer.clear_selection() => {}
            KeyCode::Esc if self.panes.side_active() => self.side_escape(),
            KeyCode::Esc if self.active_transcript().expanded() => self.close_full_detail(),
            KeyCode::Esc => self.escape(busy),
            KeyCode::Char('p') if control => self.command("model"),
            KeyCode::Char('s') if control => self.command("thinking"),
            KeyCode::Char('t') if control => self.cycle_thinking(),
            KeyCode::Char('t') if alt => self.show_tree = !self.show_tree,
            KeyCode::Char('o') if control => self.toggle_full_detail(),
            KeyCode::Char('o') if alt => self.cycle_display_mode(),
            KeyCode::Char('x') if control => self.open_agent_list(),
            KeyCode::Up if key.modifiers.is_empty() && self.steer_waits() => self.recall_queued(),
            KeyCode::Down
                if key.modifiers.is_empty()
                    && self.composer.is_empty()
                    && !self.composer.history().is_browsing()
                    && !self.agent_rows().is_empty() =>
            {
                self.open_agent_list();
            }
            KeyCode::Char('r') if super_key => {
                if self.composer.is_empty() {
                    self.command("resume");
                } else {
                    self.flash("send or clear your draft first");
                }
            }
            KeyCode::Char('r') if control => self.open_recent_prompts(),
            KeyCode::Char('g') if control => self.edit_externally(terminal),
            KeyCode::Char('l') if control => drop(terminal.clear()),
            KeyCode::Char('v') if control => self.paste_image(),
            KeyCode::F(1) => self.overlay = Some(Overlay::Help(0)),
            KeyCode::PageUp if !self.composer.overflows() => {
                let t = self.active_transcript();
                t.scroll_up(t.page());
            }
            KeyCode::PageDown if !self.composer.overflows() => {
                let t = self.active_transcript();
                t.scroll_down(t.page());
            }
            KeyCode::Home if control && self.composer.is_empty() => {
                self.active_transcript().scroll_to_top();
            }
            KeyCode::End if control && self.composer.is_empty() => {
                self.active_transcript().scroll_to_bottom();
            }
            KeyCode::Char('c') if super_key => {
                if let Some(text) = self.composer.selection() {
                    self.pending_copy =
                        Some((text.to_owned(), "copied the selection to the clipboard"));
                }
            }
            KeyCode::Char('x') if super_key => {
                if let Some(text) = self.composer.cut() {
                    self.pending_copy = Some((text, "cut the selection to the clipboard"));
                    self.command_choice = None;
                    self.update_finder();
                }
            }
            KeyCode::F(2) => self.cycle_focus(),
            KeyCode::Up if alt && self.composer.is_empty() => self.recall_queued(),
            KeyCode::Char('u') if alt => self.recall_queued(),
            KeyCode::Tab
                if self.composer.is_empty()
                    && !self.panes.side_active()
                    && self.focus.is_none()
                    && self.recallable().is_some() =>
            {
                self.recall_queued();
            }
            KeyCode::Tab if self.panes.side.is_some() && self.composer.is_empty() => {
                self.toggle_pane();
            }
            KeyCode::BackTab
                if self.panes.side.is_some() && !self.composer.text().starts_with('/') =>
            {
                self.toggle_pane();
            }
            KeyCode::Tab
                if self.composer.text().starts_with('/') && !self.composer.text().contains(' ') => {
            }
            KeyCode::Tab if self.complete_agent_argument() => {}
            KeyCode::Tab if busy && !self.composer.text().trim().is_empty() => {
                let text = self.composer.take();
                self.composer.history_mut().push(text.clone());
                self.quit_armed = None;
                self.submit(text, true);
            }
            KeyCode::Enter if busy && self.composer.is_empty() && key.modifiers.is_empty() => {
                self.promote_follow_up();
            }
            _ => match self.composer.handle_key(key) {
                ComposerAction::Submit(text) => {
                    self.quit_armed = None;
                    self.finder = None;
                    self.submit(text, false);
                }
                ComposerAction::Edited => {
                    self.command_choice = None;
                    self.update_finder();
                }
                ComposerAction::Moved => self.update_finder(),
                ComposerAction::Ignored => {}
            },
        }
    }

    fn ctrl_c(&mut self, busy: bool) {
        if busy && !self.composer.is_empty() {
            self.clear_draft();
            return;
        }
        if self
            .quit_armed
            .is_some_and(|at| at.elapsed() < QUIT_CONFIRMATION)
        {
            self.quit = true;
            return;
        }
        let cleared = !busy && !self.composer.is_empty();
        if busy {
            self.stop_running();
        } else if cleared {
            self.stashed_draft = Some(self.composer.take());
            self.finder = None;
        }
        self.quit_armed = Some(Instant::now());
        self.confirm(
            if cleared {
                "press ctrl+c again to exit · alt+z restores the draft"
            } else {
                "press ctrl+c again to exit"
            },
            QUIT_CONFIRMATION,
        );
    }

    fn escape(&mut self, busy: bool) {
        if busy || self.focus.is_some() {
            if self.press_escape(Escape::Interrupt) {
                self.stop_running();
            }
        } else if self.queue.selected().is_some() {
            self.queue.clear_selection();
        } else if !self.composer.is_empty() {
            if self.press_escape(Escape::Clear) {
                self.clear_draft();
            }
        } else if self.press_escape(Escape::Rewind) {
            self.open_rewind();
        }
    }

    fn press_escape(&mut self, gesture: Escape) -> bool {
        if self
            .esc_armed
            .is_some_and(|(armed, at)| armed == gesture && at.elapsed() < gesture.window())
        {
            self.esc_armed = None;
            self.status = None;
            return true;
        }
        self.esc_armed = Some((gesture, Instant::now()));
        self.confirm(gesture.hint(), gesture.window());
        false
    }

    fn stop_running(&mut self) {
        match self.focus {
            Some(id) => self.interrupt_focused(Scope::Main, id),
            None => self.interrupt(),
        }
    }

    fn clear_draft(&mut self) {
        self.stashed_draft = Some(self.composer.take());
        self.finder = None;
        self.flash("draft cleared · alt+z restores it");
    }

    fn restore_draft(&mut self) {
        let Some(draft) = self.stashed_draft.take() else {
            self.flash("no cleared draft to restore");
            return;
        };
        let current = self.composer.take();
        self.composer.set_text(if current.is_empty() {
            draft
        } else {
            format!("{draft}\n{current}")
        });
    }

    #[cfg(unix)]
    fn suspend(&mut self) {
        use nanocode_sys::unix::{process_group, session_of, signal};
        let result = match session_of(0) {
            Ok(session) if process_group() == session => {
                self.flash("to suspend, start nanocode from a shell with job control");
                return;
            }
            Ok(_) => signal::raise(nanocode_sys::libc::SIGTSTP),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            self.flash(format!("suspend failed: {error}"));
        }
    }

    #[cfg(not(unix))]
    fn suspend(&mut self) {
        self.flash("ctrl+z suspends to the shell only on unix");
    }

    fn toggle_full_detail(&mut self) {
        let t = self.active_transcript();
        t.toggle_expanded();
        let expanded = t.expanded();
        self.flash(if expanded {
            "full detail · ctrl+o or esc closes · alt+o cycles beautified and raw"
        } else {
            "full detail closed"
        });
    }

    fn close_full_detail(&mut self) {
        self.active_transcript()
            .set_mode(nanocode_tui::transcript::DisplayMode::Collapsed);
        self.flash("full detail closed");
    }

    fn cycle_display_mode(&mut self) {
        let t = self.active_transcript();
        let mode = t.cycle_mode();
        let label = if t.is_quiet() && !t.expanded() {
            "quiet"
        } else {
            mode.label()
        };
        self.flash(format!("tools: {label} · alt+o cycles"));
    }

    fn cycle_thinking(&mut self) {
        let (model, thinking, tier, route) = self
            .pending_switch
            .clone()
            .unwrap_or_else(|| (self.model.clone(), self.thinking, self.tier, self.route));
        let levels: Vec<_> = model
            .capabilities(nanocode::ModelTransport::Native)
            .thinking()
            .collect();
        if levels.is_empty() {
            self.flash(format!("{model} reports no thinking levels"));
            return;
        }
        let next = levels.iter().position(|l| *l == thinking).map_or_else(
            || model.default_thinking(),
            |i| levels[(i + 1) % levels.len()],
        );
        self.request_switch(model, next, tier, route);
        self.flash(if self.pending_switch.is_some() {
            format!("thinking: {next} after this turn · ctrl+t cycles")
        } else {
            format!("thinking: {next} · ctrl+t cycles")
        });
    }

    fn steer_waits(&self) -> bool {
        self.composer.is_empty()
            && !self.composer.history().is_browsing()
            && self
                .recallable()
                .is_some_and(|i| i.kind == QueueKind::Steer)
    }

    fn command_popup_key(&mut self, key: KeyEvent) -> bool {
        let code = match key.code {
            KeyCode::Char('k') if key.modifiers == KeyModifiers::CONTROL => KeyCode::Up,
            KeyCode::Char('j') if key.modifiers == KeyModifiers::CONTROL => KeyCode::Down,
            c @ (KeyCode::Up | KeyCode::Down | KeyCode::Tab | KeyCode::Enter)
                if key.modifiers.is_empty() =>
            {
                c
            }
            _ => return false,
        };
        let Some(crate::commands::Popup::Choices {
            mut candidates,
            selected,
        }) = self.command_popup()
        else {
            return false;
        };
        match (code, selected) {
            (KeyCode::Up | KeyCode::Down, _) if !self.composer.history().is_browsing() => {
                let n = candidates.len();
                let i = match (selected, code == KeyCode::Down) {
                    (Some(i), true) => (i + 1) % n,
                    (Some(i), false) => (i + n - 1) % n,
                    (None, true) => 0,
                    (None, false) => n - 1,
                };
                self.choose_command(&candidates[i]);
                true
            }
            (KeyCode::Tab, None) => {
                if !self.complete_agent_argument() {
                    self.composer.set_text(candidates.swap_remove(0).completion);
                }
                true
            }
            (KeyCode::Tab, Some(i)) => {
                self.composer.set_text(candidates.swap_remove(i).completion);
                true
            }
            (KeyCode::Enter, Some(i)) => {
                let text = candidates.swap_remove(i).completion.trim_end().to_owned();
                if crate::commands::needs_argument(&text) {
                    self.composer.set_text(format!("{text} "));
                    return true;
                }
                drop(self.composer.take());
                self.composer.history_mut().push(text.clone());
                self.quit_armed = None;
                self.finder = None;
                self.submit(text, false);
                true
            }
            _ => false,
        }
    }

    fn promote_follow_up(&mut self) {
        let _span = self.action_span("promote_follow_up");
        let latest = self
            .queue
            .items()
            .iter()
            .rev()
            .find(|i| {
                i.kind == QueueKind::FollowUp
                    && i.state == QueueState::Pending
                    && !self.resumes.contains_key(&i.id)
            })
            .map(|i| i.id.clone());
        match latest {
            Some(id) => {
                self.queue.convert(&id, QueueKind::Steer);
                self.flush_pending_steers();
            }
            None => self.flash("nothing queued to steer with"),
        }
    }

    fn open_recent_prompts(&mut self) {
        let _span = self.action_span("open_recent_prompts");
        let mut seen = HashSet::new();
        let entries: Vec<String> = self
            .composer
            .history()
            .entries()
            .iter()
            .rev()
            .filter(|e| !e.starts_with('/') && seen.insert(e.as_str()))
            .cloned()
            .collect();
        if entries.is_empty() {
            self.flash("no recent prompts");
            return;
        }
        let items = entries
            .iter()
            .map(|e| PickerItem::choice(e.replace('\n', " ⏎ ")))
            .collect();
        let picker = Picker::new("Recent prompts", items)
            .filterable()
            .footer("type to filter · enter to edit · esc cancel");
        self.overlay = Some(Overlay::Picker(PickerPurpose::Recent(entries), picker));
    }

    fn edit_externally(&mut self, terminal: &mut TerminalSession) {
        let _span = self.action_span("edit_externally");
        if let Some(address) = crate::nvim::server() {
            if self.host_edit.is_some() {
                self.flash("draft already open in neovim");
                return;
            }
            self.next_local = self.next_local.saturating_add(1);
            let id = self.next_local;
            let path = std::env::temp_dir()
                .join(format!("nanocode-prompt-{}-{id}.md", std::process::id()));
            let original = self.composer.text().to_owned();
            if let Err(e) = std::fs::write(&path, &original) {
                self.notice(
                    NoticeLevel::Error,
                    format!("could not write {}: {e}", path.display()),
                );
                return;
            }
            let tx = self.tx.clone();
            let task_path = path.clone();
            let task = nanocode_platform::spawn_task(async move {
                let outcome = crate::nvim::edit_in_host(address, task_path).await;
                drop(tx.send(AppEvent::HostEditFinished { id, outcome }));
            });
            self.host_edit = Some(HostEdit {
                id,
                path,
                original,
                task,
            });
            self.flash("editing draft in neovim");
            return;
        }
        let path = std::env::temp_dir().join(format!("nanocode-prompt-{}.md", std::process::id()));
        if let Err(e) = std::fs::write(&path, self.composer.text()) {
            self.notice(
                NoticeLevel::Error,
                format!("could not write {}: {e}", path.display()),
            );
            return;
        }
        let editor = std::env::var("VISUAL")
            .or_else(|_| std::env::var("EDITOR"))
            .unwrap_or_else(|_| "vi".to_owned());
        let Some(words) = shlex_words(&editor).filter(|w| !w.is_empty()) else {
            self.notice(
                NoticeLevel::Error,
                format!("could not parse editor command {editor:?}"),
            );
            drop(std::fs::remove_file(&path));
            return;
        };
        drop(terminal.suspend());
        let status = std::process::Command::new(&words[0])
            .args(&words[1..])
            .arg(&path)
            .status();
        drop(terminal.resume());
        match status {
            Ok(s) if s.success() => match std::fs::read_to_string(&path) {
                Ok(text) => self.composer.set_text(text.trim_end_matches('\n')),
                Err(e) => self.notice(
                    NoticeLevel::Error,
                    format!("could not read {}: {e}", path.display()),
                ),
            },
            Ok(s) => self.flash(format!("{editor} exited with {s}; draft unchanged")),
            Err(e) => self.notice(NoticeLevel::Error, format!("could not run {editor}: {e}")),
        }
        drop(std::fs::remove_file(&path));
    }

    fn apply_host_edit(&mut self, edit: &HostEdit, text: &str) {
        let edited = text.strip_suffix('\n').unwrap_or(text);
        let current = self.composer.text();
        if text != edit.original && edited != edit.original && edited != current {
            if current != edit.original {
                self.notice(
                    NoticeLevel::Warning,
                    format!(
                        "draft changed in both editors. Kept this draft and saved Neovim edits at {}",
                        edit.path.display()
                    ),
                );
                return;
            }
            self.composer.set_text(edited);
        }
        drop(std::fs::remove_file(&edit.path));
    }

    fn finish_host_edit(&mut self, id: u64, outcome: crate::nvim::HostEditOutcome) {
        let Some(edit) = self.host_edit.take() else {
            return;
        };
        if edit.id != id {
            self.host_edit = Some(edit);
            return;
        }
        match outcome {
            crate::nvim::HostEditOutcome::Closed(text) => self.apply_host_edit(&edit, &text),
            crate::nvim::HostEditOutcome::Disconnected(reason) => {
                let p = edit.path.display();
                let detail = match std::fs::read_to_string(&edit.path) {
                    Ok(text) => {
                        let saved = text.trim_end_matches('\n');
                        if saved != edit.original {
                            if self.composer.text() == edit.original {
                                self.composer.set_text(saved);
                                format!("restored saved draft (file kept at {p})")
                            } else {
                                format!("kept current draft and saved file at {p}")
                            }
                        } else {
                            format!("draft preserved at {p}")
                        }
                    }
                    Err(_) => "draft preserved".to_owned(),
                };
                self.notice(
                    NoticeLevel::Warning,
                    format!("neovim host disconnected ({reason}); {detail}"),
                );
            }
            crate::nvim::HostEditOutcome::Failed(reason) => {
                drop(std::fs::remove_file(&edit.path));
                self.notice(NoticeLevel::Error, format!("{reason}; draft unchanged"));
            }
        }
    }

    fn recallable(&self) -> Option<&QueuedPrompt> {
        self.queue.items().iter().rev().find(|i| {
            !(i.kind == QueueKind::FollowUp && i.state == QueueState::Sent)
                && !self.resumes.get(&i.id).is_some_and(|(_, durable)| *durable)
        })
    }

    fn recall_queued(&mut self) {
        let _span = self.action_span("recall_queued");
        let Some(item) = self.recallable().cloned() else {
            self.flash("nothing queued");
            return;
        };
        if item.kind == QueueKind::Steer
            && item.state == QueueState::Sent
            && let Some(control) = control_of(&self.turn)
        {
            let (id, tx, text) = (item.id.clone(), self.tx.clone(), item.text.clone());
            nanocode_platform::spawn_task(async move {
                let msg = match control.withdraw_steer(id).await {
                    Ok(true) => return,
                    Ok(false) => format!("steer was already delivered: {text}"),
                    Err(e) => format!("withdraw failed: {e}"),
                };
                drop(tx.send(AppEvent::Notice(NoticeLevel::Warning, msg)));
            });
        }
        self.queue.remove(&item.id);
        self.resumes.remove(&item.id);
        if let Some(a) = self.attachments_by_id.remove(&item.id) {
            self.attachments.extend(a);
        }
        self.composer.set_text(if self.composer.is_empty() {
            item.text
        } else {
            format!("{}\n{}", item.text, self.composer.text())
        });
    }

    fn submit(&mut self, text: String, queue: bool) {
        let _span = self.action_span("submit");
        if !crate::history::recordable(&text) {
            let entries = self
                .composer
                .history()
                .entries()
                .iter()
                .filter(|e| crate::history::recordable(e))
                .cloned()
                .collect();
            *self.composer.history_mut() = History::new(entries);
        }
        if let Some(path) = &self.history_path {
            crate::history::append(path, &text);
        }
        self.stashed_draft = None;
        if self.panes.side_active() {
            self.side_submit(text);
            return;
        }
        self.transcript.scroll_to_bottom();
        if let Some(cmd) = text.strip_prefix('/')
            && !cmd.starts_with('/')
        {
            self.command(cmd.trim());
            return;
        }
        if let Some(cmd) = text.strip_prefix('!')
            && !cmd.trim().is_empty()
        {
            self.run_shell(cmd.trim().to_owned());
            return;
        }
        if let Some(id) = self.focus {
            if !self.attachments.is_empty() {
                self.flash("attachments go to the main thread; /agent returns to it");
            }
            self.message_focused(Scope::Main, id, text);
            return;
        }
        if self.moved {
            self.composer.set_text(text);
            self.flash(OWNER_MOVED);
            return;
        }
        let attachments = std::mem::take(&mut self.attachments);
        match self.turn {
            TurnState::Running { .. } | TurnState::Starting(_) | TurnState::External(_) => {
                let kind = if queue {
                    QueueKind::FollowUp
                } else {
                    QueueKind::Steer
                };
                let id = self.enqueue(kind, text);
                self.attachments_by_id.insert(id, attachments);
                if queue {
                    self.flash("queued for after this turn · tab on an empty prompt takes it back");
                } else {
                    self.flush_pending_steers();
                }
            }
            TurnState::Idle
                if self.agent.is_none() || self.pending_switch.is_some() || self.starting =>
            {
                let id = self.enqueue(QueueKind::FollowUp, text);
                self.attachments_by_id.insert(id, attachments);
            }
            TurnState::Idle if self.hold_queue => {
                self.hold_queue = false;
                let id = self.enqueue(QueueKind::FollowUp, text);
                self.attachments_by_id.insert(id, attachments);
                self.after_turn();
            }
            TurnState::Idle => {
                self.next_attachments = attachments;
                self.start_turn(text);
            }
        }
    }

    pub(crate) fn deliver_to_main(&mut self, text: String) {
        let _span = self.action_span("deliver_to_main");
        match self.turn {
            TurnState::Idle
                if self.agent.is_none() || self.pending_switch.is_some() || self.starting =>
            {
                self.enqueue(QueueKind::FollowUp, text);
            }
            TurnState::Idle => self.start_turn(text),
            _ => {
                self.enqueue(QueueKind::Steer, text);
                self.flush_pending_steers();
            }
        }
    }

    fn adapt_model(&mut self, route: Route, model: ModelSelection) -> Option<ModelSelection> {
        let family = self.model.family();
        match crate::host::follows_harness(&self.host.config.clients, route, &model, &family) {
            true => Some(crate::host::on_harness(&model, &family)),
            false if family.as_str() == nanocode::freehand::FAMILY => {
                self.notice(
                    NoticeLevel::Error,
                    crate::host::harness_mismatch(route, &model, &family),
                );
                None
            }
            false => Some(model),
        }
    }

    pub(crate) fn command(&mut self, command: &str) {
        let (name, argument) = command
            .split_once(' ')
            .map_or((command, ""), |(n, rest)| (n, rest.trim()));
        let _span = nanocode_trace::info_span!(target: "nanocode", "nc.command", command.name = name, session.id = self.agent.as_ref().map(|a| a.session_id())).entered();
        let name = match name {
            "m" | "models" => "model",
            n => n,
        };
        match name {
            "model" if self.session_started => {
                self.flash(
                    "the model is fixed for this thread; use /new before choosing another model",
                );
            }
            "model" if argument.is_empty() => self.open_models(),
            "model" if argument == crate::tempo::Tempo::PREFIX => self.browse_tempo(),
            "harness" if self.session_started => {
                self.flash(
                    "the harness is fixed for this thread; use /new before choosing another harness",
                );
            }
            "harness" if argument.is_empty() => {
                let picker = models::harness_picker(&self.model.family(), |family| {
                    self.harness_model(family)
                        .map_or_else(|e| e, |(route, model)| route.label(&model))
                });
                self.overlay = Some(Overlay::Picker(PickerPurpose::Harness, picker));
            }
            "harness" => match argument.to_lowercase().as_str() {
                "codex" => self.choose_harness(&nanocode::HarnessFamily::Codex),
                "claude" => self.choose_harness(&nanocode::HarnessFamily::Claude),
                other => self.notice(
                    NoticeLevel::Error,
                    format!("unknown harness {other:?}; use /harness codex or /harness claude"),
                ),
            },
            "model" => {
                let resolved = self
                    .host
                    .config
                    .clients
                    .resolve(argument)
                    .and_then(|(r, m)| match &self.host.config.gateway {
                        Some(gw) if r == Route::Native => gw.check(&m).map(|()| (r, m)),
                        _ => Ok((r, m)),
                    });
                match resolved {
                    Ok((route, model)) => {
                        let Some(model) = self.adapt_model(route, model) else {
                            return;
                        };
                        let picker = models::thinking_picker(&model, route, self.thinking);
                        self.overlay = Some(Overlay::Picker(
                            PickerPurpose::Thinking(model, route),
                            picker,
                        ));
                    }
                    Err(e) => self.notice(NoticeLevel::Error, e.to_string()),
                }
            }
            "thinking" | "effort" | "reasoning" if argument.is_empty() => {
                self.open_dial(self.model.clone(), self.route, self.thinking, false);
            }
            "thinking" | "effort" | "reasoning" => match crate::host::parse_thinking(argument) {
                Ok(t) => self.request_switch(self.model.clone(), t, self.tier, self.route),
                Err(e) => self.notice(NoticeLevel::Error, e.to_string()),
            },
            "fast" if argument == "on" => self.switch_tier(ServiceTier::Fast),
            "fast" if argument == "off" => self.switch_tier(ServiceTier::Standard),
            "ultrafast" => self.ultrafast(argument),
            "fast" | "tier" => {
                let tiers: Vec<_> = self
                    .model
                    .capabilities(nanocode::ModelTransport::Native)
                    .service_tiers()
                    .collect();
                let tier = if argument.is_empty() {
                    let cur = tiers.iter().position(|t| *t == self.tier).unwrap_or(0);
                    tiers[(cur + 1) % tiers.len()]
                } else {
                    match crate::host::parse_tier(argument) {
                        Ok(t) => t,
                        Err(e) => return self.notice(NoticeLevel::Error, e.to_string()),
                    }
                };
                self.request_switch(self.model.clone(), self.thinking, tier, self.route);
            }
            "btw" => self.btw(argument.to_owned()),
            "rename" => self.rename(argument),
            "collapse" => self.collapse_side(),
            "split" => self.split_side(),
            "close" => self.close_side(),
            "zoom" => self.zoom_pane(),
            "login" | "provider" if argument.is_empty() => self.open_login(),
            "login" | "provider" => self.login(argument),
            "mcp" if matches!(argument, "" | "list") => self.mcp_servers(),
            "wallet" => self.wallet(argument),
            "default" | "defaults" => self.save_defaults(argument),
            "pass" => self.pass(argument),
            "resume" | "sessions" => self.open_session_picker(),
            "new" | "clear" => self.new_session(),
            "reset" => self.reset_session(),
            "fork" => self.open_rewind(),
            "agents" => self.agents_command(argument),
            name if self
                .host
                .config
                .clients
                .panel_command()
                .is_some_and(|(cmd, _)| cmd.strip_prefix('/') == Some(name)) =>
            {
                self.show_panel = !self.show_panel;
            }
            "stop" | "stop-agent" => self.stop_command(Scope::Main, argument),
            "compact" => self.compact(),
            "hands" | "runner" => self.runner_command(argument),
            "session" | "status" => self.status_report(),
            "stats" => self.slash.terminal = Some(crate::slash::TerminalRequest::Stats),
            "version" => self.version(),
            "sound" => self.sound(argument),
            "statusline" => self.statusline(argument),
            "id" => match self.session_id() {
                Some(session) => {
                    self.notice(NoticeLevel::Info, format!("session {session}"));
                    self.pending_copy = Some((session, "copied the session id to the clipboard"));
                }
                None => self.flash("no session yet; send a message to start one"),
            },
            "expand" => self.active_transcript().toggle_expanded(),
            "quiet" => self.toggle_quiet(),
            "agent" | "focus" => self.focus_command(Scope::Main, argument),
            "theme" if argument.is_empty() => self.open_theme_picker(),
            "theme" => self.set_theme(argument),
            "copy" => self.copy_last_reply(),
            "context" | "usage" => self.context_report(),
            "skills" | "skill" => self.open_skills(),
            "image" | "img" => self.attach_image(argument),
            "paste" => self.paste_image(),
            "images" => self.images(argument),
            "detach" => self.images("clear"),
            "mouse" => self.toggle_mouse = true,
            "vim" => self.vim_command(argument),
            "help" => self.open_help(),
            "keys" | "?" => self.overlay = Some(Overlay::Help(0)),
            "quit" | "exit" | "q" => self.quit = true,
            "reload" | "restart" => self.request_reload(true),
            other => {
                let extra = self.host.config.clients.panel_command();
                self.notice(
                    NoticeLevel::Warning,
                    match crate::commands::closest(other, extra) {
                        Some(cmd) => format!("unknown command /{other}; did you mean {cmd}?"),
                        None => format!("unknown command /{other}; try /help"),
                    },
                );
            }
        }
    }

    pub fn runner_status(&self) -> String {
        let runners = self.host.runtime.list_runners();
        let servers = self.host.runtime.runner_servers();
        if runners.is_empty() && servers.is_empty() {
            return "local tools".into();
        }
        let selected = self.agent.as_ref().and_then(|a| {
            match self
                .host
                .runtime
                .runner_pool()
                .code_mode_executors()
                .selection(a.session_id())
            {
                ExecutorSelection::Executor(name) => Some(format!("exec on {name}")),
                ExecutorSelection::Local => None,
            }
        });
        selected
            .into_iter()
            .chain(
                runners
                    .into_iter()
                    .map(|r| format!("{} {}", r.name, runner_status_label(&r.status))),
            )
            .chain(
                servers
                    .iter()
                    .map(|s| format!("listening {}", s.endpoint())),
            )
            .collect::<Vec<_>>()
            .join(" · ")
    }

    fn runner_list(&self) -> String {
        let pool = self.host.runtime.runner_pool();
        let executors = pool.code_mode_executors();
        let (label, snapshot) = match &self.agent {
            Some(a) => (
                "Session exec target",
                executors
                    .for_session(a.session_id(), &a.session().lineage.root_session_id, None)
                    .selection_snapshot(Some(a.session_id())),
            ),
            None => (
                "New session exec target",
                executors.selection_snapshot(None),
            ),
        };
        let readiness = snapshot.readiness();
        let placement = match snapshot.target() {
            Some(ExecutorSelection::Local) => {
                format!("{label} this machine ({}, {readiness})", snapshot.reason())
            }
            Some(ExecutorSelection::Executor(name)) => {
                format!("{label} {name} ({}, {readiness})", snapshot.reason())
            }
            None => format!("{label} pending ({readiness})"),
        };
        let mut lines = vec![placement];
        let (runners, servers) = (pool.list(), pool.servers());
        if runners.is_empty() && servers.is_empty() {
            lines.push("no runners or listeners".to_owned());
        }
        lines.extend(
            runners
                .iter()
                .map(|r| runner_info(r, executors.get(&r.name).map(|h| h.runs_cells()))),
        );
        lines.extend(
            servers
                .iter()
                .map(|s| format!("listening {}", s.endpoint())),
        );
        lines.join("\n")
    }

    fn runner_command(&mut self, argument: &str) {
        let _span = self.action_span("runner_command");
        let Some(words) = shlex_words(argument) else {
            self.notice(NoticeLevel::Error, "unterminated quote in /hands command");
            return;
        };
        let action = match crate::commands::RunnerCommand::try_parse_from(
            std::iter::once("/hands".to_owned()).chain(words),
        ) {
            Ok(cmd) => cmd.action.unwrap_or(crate::commands::RunnerAction::List),
            Err(e) => {
                let level = if e.use_stderr() {
                    NoticeLevel::Error
                } else {
                    NoticeLevel::Info
                };
                self.notice(level, e.to_string());
                return;
            }
        };
        let runtime = self.host.runtime.clone();
        match action {
            crate::commands::RunnerAction::List => {
                self.notice(NoticeLevel::Info, self.runner_list())
            }
            crate::commands::RunnerAction::Connect {
                url,
                token,
                name,
                replace,
            } => {
                let mut runner = Runner::connect(url);
                if let Some(t) = token {
                    runner = runner.token(t);
                }
                if let Some(n) = name {
                    runner = runner.name(n);
                }
                runner = if replace {
                    runner.replace()
                } else {
                    runner.alongside()
                };
                let session = self.session_id();
                self.spawn_event(async move {
                    let (level, msg) = match runtime.connect_runner(runner).await {
                        Ok(h) => {
                            let info = h.info();
                            if let Some(s) = session
                                .filter(|_| info.protocol == RunnerProtocol::CodeMode && !replace)
                            {
                                runtime.runner_pool().code_mode_executors().select(
                                    &s,
                                    Some(ExecutorSelection::Executor(info.name.as_str().into())),
                                );
                            }
                            (
                                NoticeLevel::Info,
                                format!("connected runner {}", runner_info(&info, None)),
                            )
                        }
                        Err(e) => (NoticeLevel::Error, format!("runner connection failed: {e}")),
                    };
                    AppEvent::Notice(level, msg)
                });
                self.flash("connecting runner…");
            }
            crate::commands::RunnerAction::Listen { address, token } => {
                let mut config = RunnerServerConfig::listen(address.to_string());
                if let Some(a) = &self.agent {
                    config = config.session(a.session_id());
                }
                if let Some(t) = token {
                    config = config.token(t);
                }
                self.spawn_event(async move {
                    AppEvent::RunnerListening(
                        runtime
                            .listen_for_runners(config)
                            .await
                            .map_err(|e| e.to_string()),
                    )
                });
                self.flash("opening runner listener…");
            }
            crate::commands::RunnerAction::Select { name } => {
                let Some(session) = self.session_id() else {
                    self.notice(NoticeLevel::Error, "no active session to route");
                    return;
                };
                let executors = runtime.runner_pool().code_mode_executors();
                if let Some(e) = name.as_deref().and_then(|n| executors.connected(n).err()) {
                    self.notice(NoticeLevel::Error, e.to_string());
                    return;
                }
                let (sel, msg) = match name {
                    None => (
                        ExecutorSelection::Local,
                        "exec cells run on this machine".to_owned(),
                    ),
                    Some(n) => (
                        ExecutorSelection::Executor(n.as_str().into()),
                        format!("exec cells run on {n}"),
                    ),
                };
                executors.select(&session, Some(sel));
                self.notice(NoticeLevel::Info, msg);
            }
            crate::commands::RunnerAction::Disconnect { name } => {
                self.spawn_event(async move {
                    let (level, msg) = match runtime.disconnect_runner(&name).await {
                        Ok(_) => (NoticeLevel::Info, format!("disconnected runner {name}")),
                        Err(e) => (NoticeLevel::Error, format!("runner disconnect failed: {e}")),
                    };
                    AppEvent::Notice(level, msg)
                });
            }
            crate::commands::RunnerAction::StopListening => {
                let servers = runtime.runner_servers();
                let tx = self.tx.clone();
                nanocode_platform::spawn_task(async move {
                    for server in servers {
                        if let Err(e) = server.stop().await {
                            drop(tx.send(AppEvent::Notice(NoticeLevel::Error, e.to_string())));
                            return;
                        }
                    }
                    drop(tx.send(AppEvent::Notice(
                        NoticeLevel::Info,
                        "stopped runner listeners".into(),
                    )));
                    drop(tx.send(AppEvent::SyncListeners));
                });
            }
        }
    }

    fn overlay_key(&mut self, key: KeyEvent) {
        let _span = self.action_span("overlay_key");
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == KeyCode::Char('c') {
            self.close_overlay();
            return;
        }
        let toggled = control
            && matches!(
                (&self.overlay, key.code),
                (
                    Some(
                        Overlay::Picker(
                            PickerPurpose::Model(_)
                                | PickerPurpose::LoadingTempo
                                | PickerPurpose::Tempo(_)
                                | PickerPurpose::Thinking(..)
                                | PickerPurpose::Tier(..),
                            _,
                        ) | Overlay::Dial { .. }
                    ),
                    KeyCode::Char('p'),
                ) | (
                    Some(Overlay::Picker(PickerPurpose::Agents(_), _)),
                    KeyCode::Char('x')
                )
            );
        if toggled {
            self.overlay = None;
            return;
        }
        let Some(overlay) = &mut self.overlay else {
            return;
        };
        let action = match overlay {
            Overlay::Help(section) => {
                let n = crate::help::SECTIONS.len();
                match key.code {
                    KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::F(1) => {
                        self.overlay = None;
                    }
                    KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                        *section = (*section + 1) % n
                    }
                    KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
                        *section = (*section + n - 1) % n;
                    }
                    _ => {}
                }
                return;
            }
            Overlay::Dial { dial, .. } => {
                match dial.handle_key(key) {
                    DialAction::Cancelled => self.overlay = None,
                    DialAction::Selected(index) => {
                        if let Some(Overlay::Dial {
                            model,
                            route,
                            levels,
                            then_tier,
                            ..
                        }) = self.overlay.take()
                            && let Some(&thinking) = levels.get(index)
                        {
                            if then_tier {
                                self.after_thinking(model, thinking, route);
                            } else {
                                self.request_switch(model, thinking, self.tier, route);
                            }
                        }
                    }
                    DialAction::Changed | DialAction::Ignored => {}
                }
                return;
            }
            Overlay::Picker(_, picker) => picker.handle_key(key),
        };
        match action {
            PickerAction::Cancelled
                if matches!(
                    overlay,
                    Overlay::Picker(PickerPurpose::LoadingTempo | PickerPurpose::Tempo(_), _)
                ) =>
            {
                self.open_models();
            }
            PickerAction::Cancelled => self.close_overlay(),
            PickerAction::Selected(index) => {
                if let Some(Overlay::Picker(purpose, picker)) = self.overlay.take() {
                    self.picked(purpose, &picker, index);
                }
            }
            PickerAction::Changed | PickerAction::Ignored => {}
        }
    }

    fn close_overlay(&mut self) {
        if let Some(Overlay::Picker(PickerPurpose::Session(_), _)) = self.overlay.take()
            && self.agent.is_none()
            && !self.starting
        {
            self.quit = true;
        }
    }

    fn open_models(&mut self) {
        let (picker, choices) = models::model_picker(
            &self.model,
            self.route,
            models::Menu::Main(&self.host.config),
        );
        self.overlay = Some(Overlay::Picker(PickerPurpose::Model(choices), picker));
    }

    fn browse_tempo(&mut self) {
        let Some(tempo) = self.host.config.clients.tempo_models().cloned() else {
            self.flash("Tempo models are unavailable in this session");
            return;
        };
        self.overlay = Some(Overlay::Picker(
            PickerPurpose::LoadingTempo,
            Picker::new(
                "Loading Tempo models…",
                vec![PickerItem::choice("Back to models")],
            ),
        ));
        self.spawn_event(async move {
            tempo.load().await;
            AppEvent::TempoLoaded
        });
    }

    pub(crate) fn open_dial(
        &mut self,
        model: ModelSelection,
        route: Route,
        thinking: Thinking,
        then_tier: bool,
    ) {
        let _span = self.action_span("open_dial");
        match models::thinking_dial(&model, route, thinking, &self.theme) {
            Some((dial, levels)) => {
                self.overlay = Some(Overlay::Dial {
                    model,
                    route,
                    levels,
                    then_tier,
                    dial,
                });
            }
            None => self.notice(
                NoticeLevel::Error,
                format!("{model} reports no thinking levels"),
            ),
        }
    }

    fn harness_model(
        &self,
        family: &nanocode::HarnessFamily,
    ) -> std::result::Result<(Route, ModelSelection), String> {
        Ok(match self.route {
            _ if *family == self.model.family() => (self.route, self.model.clone()),
            Route::Tempo => (Route::Tempo, crate::host::on_harness(&self.model, family)),
            Route::Offline => (Route::Offline, crate::host::on_harness(&self.model, family)),
            Route::Native | Route::Boundless | Route::OpenCodeGo | Route::OpenRouter => (
                Route::Native,
                self.host.config.clients.default_model(Some(family))?,
            ),
        })
    }

    fn choose_harness(&mut self, family: &nanocode::HarnessFamily) {
        if *family == self.model.family() {
            self.flash(format!("already on the {} harness", family_label(family)));
            return;
        }
        let (route, model) = match self.harness_model(family) {
            Ok(chosen) => chosen,
            Err(e) => return self.notice(NoticeLevel::Error, e),
        };
        let cap = model.capabilities(nanocode::ModelTransport::Native);
        self.request_switch(
            model,
            cap.normalize_thinking(self.thinking),
            cap.normalize_service_tier(self.tier),
            route,
        );
    }

    fn after_thinking(&mut self, model: ModelSelection, thinking: Thinking, route: Route) {
        let tiers = models::tier_options(&model);
        if tiers.len() > 1 {
            let picker = models::tier_picker(&model, &tiers, self.tier);
            self.overlay = Some(Overlay::Picker(
                PickerPurpose::Tier(model, thinking, route),
                picker,
            ));
        } else {
            self.request_switch(model, thinking, ServiceTier::Standard, route);
        }
    }

    fn picked(&mut self, purpose: PickerPurpose, picker: &Picker, index: usize) {
        let _span = self.action_span("picked");
        match purpose {
            PickerPurpose::LoadingTempo => self.open_models(),
            PickerPurpose::Model(choices) | PickerPurpose::Tempo(choices) => {
                let (route, model) = match choices.into_iter().nth(index) {
                    Some(models::Choice::BrowseTempo) => return self.browse_tempo(),
                    Some(models::Choice::Select(r, m)) => (r, m),
                    Some(models::Choice::Header) | None => return,
                };
                let Some(model) = self.adapt_model(route, model) else {
                    return;
                };
                let thinking = if model.supports_thinking(self.thinking) {
                    self.thinking
                } else {
                    model.default_thinking()
                };
                self.open_dial(model, route, thinking, true);
            }
            PickerPurpose::Harness => {
                if let Some(family) = models::harness_at(index) {
                    self.choose_harness(&family);
                }
            }
            PickerPurpose::Thinking(model, route) => {
                if let Some(thinking) = models::thinking_at(&model, picker, index) {
                    self.after_thinking(model, thinking, route);
                }
            }
            PickerPurpose::Tier(model, thinking, route) => {
                if let Some(&tier) = models::tier_options(&model).get(index) {
                    self.request_switch(model, thinking, tier, route);
                }
            }
            PickerPurpose::Theme => {
                if let Some(item) = picker.items().get(index) {
                    let name = item.label.clone();
                    self.set_theme(&name);
                }
            }
            PickerPurpose::Skill(names) => {
                if let Some(name) = names.get(index) {
                    self.composer.insert_str(&format!("Use the {name} skill: "));
                }
            }
            PickerPurpose::Rewind(rewinds) => {
                if let Some(r) = rewinds.get(index) {
                    self.rewind(r.clone());
                }
            }
            PickerPurpose::Help(entries) => {
                if let Some(Some(entry)) = entries.get(index) {
                    self.help_picked(entry);
                }
            }
            PickerPurpose::StatusLine => self.statusline_picked(index),
            PickerPurpose::Login => self.login_picked(index),
            PickerPurpose::Agents(ids) => {
                if let Some(&id) = ids.get(index) {
                    self.switch_agent(id);
                }
            }
            PickerPurpose::Recent(entries) => {
                if let Some(entry) = entries.get(index) {
                    self.composer.set_text(entry.clone());
                }
            }
            PickerPurpose::Session(sessions) => {
                if let Some(id) = sessions.session_id(index) {
                    self.resume(id.to_owned());
                }
            }
        }
    }
}

fn control_of(turn: &TurnState) -> Option<TurnControl> {
    match turn {
        TurnState::Running { control, .. } => Some(control.clone()),
        _ => None,
    }
}

pub async fn apply_tier(agent: &Agent, model: &ModelSelection, tier: ServiceTier) -> Result<()> {
    if tier != ServiceTier::Standard || model.supports_fast_mode() {
        agent.set_service_tier(tier).await?;
    }
    Ok(())
}

#[inline(never)]
pub async fn open_session(
    host: &Host,
    session_id: &str,
    thinking_override: Option<Thinking>,
    tier_override: Option<ServiceTier>,
) -> Result<Ready> {
    Box::pin(async move {
        let store = host
            .config
            .store
            .as_ref()
            .ok_or("resume requires durability; remove --ephemeral")?;
        let mut stored = nanocode_trace::Instrument::instrument(
            store.load(session_id),
            nanocode_trace::info_span!(target: "nanocode", "nc.session.load", session.id = session_id),
        )
        .await?;
        let model = stored.summary.record.model.clone();
        let route = Route::of(stored.summary.record.provider.as_deref())?;
        if !host.config.clients.serves_route(route) {
            return Err(format!(
                "session {session_id} runs {}, which this build does not offer",
                route.label(&model)
            )
            .into());
        }
        let checkpoint_thinking = stored.checkpoint_thinking()?;
        let recorded_tier = stored
            .checkpoint_service_tier()?
            .or_else(|| stored.summary.record.initial.map(|i| i.service_tier));
        let opened_thinking = checkpoint_thinking.unwrap_or_else(|| model.default_thinking());
        let thinking = thinking_override
            .or(checkpoint_thinking)
            .or_else(|| stored.summary.record.initial.map(|i| i.thinking))
            .unwrap_or(opened_thinking);
        let cap = model.capabilities(nanocode::ModelTransport::Native);
        cap.check_thinking(thinking)?;
        let pending = pending_turns(&stored.turns, stored.in_progress.as_deref())?;
        let prompts = stored
            .turns
            .iter()
            .filter(|t| t.status != nanocode::durability::TurnStatus::Pending)
            .filter_map(|t| t.preview.clone())
            .collect();
        let history = stored.take_transcript()?;
        let (agent, events) = nanocode_trace::Instrument::instrument(
            host.open(store, stored),
            nanocode_trace::info_span!(target: "nanocode", "nc.session.restore", session.id = session_id),
        )
        .await?;
        if thinking != opened_thinking {
            agent.set_thinking(thinking).await?;
        }
        let tier = match tier_override {
            Some(tier) => {
                cap.check_service_tier(tier)?;
                apply_tier(&agent, &model, tier).await?;
                tier
            }
            None => recorded_tier.unwrap_or_default(),
        };
        Ok(Ready {
            notice: format!("resumed session {session_id} · {} · thinking {thinking}", route.label(&model)),
            agent,
            events,
            model,
            route,
            thinking,
            tier,
            history: Some(history),
            reset_transcript: true,
            pending,
            prompts,
        })
    })
    .await
}

fn report_owner_moved(
    tx: &UnboundedSender<AppEvent>,
    generation: u64,
    error: &nanocode::NanocodeError,
) {
    if owner_moved(error) {
        drop(tx.send(AppEvent::OwnerMoved { generation }));
    }
}

fn owner_moved(error: &nanocode::NanocodeError) -> bool {
    use nanocode::durability::{Error, StoreError};
    match error {
        nanocode::NanocodeError::ExecutionPolicy { source, .. } => {
            source.downcast_ref::<Error>().is_some_and(|e| {
                matches!(
                    e,
                    Error::ModelOwnerFenced | Error::Store(StoreError::Fenced)
                )
            }) || source
                .downcast_ref::<nanocode::NanocodeError>()
                .is_some_and(owner_moved)
        }
        nanocode::NanocodeError::Shutdown(inner) => owner_moved(inner),
        _ => false,
    }
}

fn operation_active(error: &nanocode::NanocodeError) -> bool {
    matches!(
        error,
        nanocode::NanocodeError::ExecutionPolicy { source, .. }
            if matches!(
                source.downcast_ref::<nanocode::durability::Error>(),
                Some(nanocode::durability::Error::OperationActive { .. })
            )
    )
}

fn pending_turns(
    turns: &[nanocode::durability::StoredTurn],
    in_progress: Option<&str>,
) -> Result<Vec<PendingTurn>> {
    turns
        .iter()
        .filter(|t| t.status == nanocode::durability::TurnStatus::Pending)
        .map(|turn| {
            let input = turn.input.get("prompt").unwrap_or(&turn.input).clone();
            let prompt = serde_json::from_value::<Prompt>(input)
                .map_err(|e| format!("pending turn {} has an unreadable prompt: {e}", turn.id))?;
            Ok::<_, crate::host::Error>(PendingTurn {
                id: turn.id.clone(),
                text: turn.preview.clone().unwrap_or_default(),
                prompt,
                shown: in_progress == Some(turn.id.as_str()),
            })
        })
        .collect()
}

pub fn subagent_status(status: &AgentStatus) -> (NodeStatus, String) {
    match status {
        AgentStatus::Pending => (NodeStatus::Pending, String::new()),
        AgentStatus::Running => (NodeStatus::Running, String::new()),
        AgentStatus::Completed { output } => {
            let text = match output {
                serde_json::Value::String(t) => t.clone(),
                serde_json::Value::Null => String::new(),
                other => other.to_string(),
            };
            (NodeStatus::Completed, first_line(&text))
        }
        AgentStatus::Interrupted => (NodeStatus::Idle, "interrupted".into()),
        AgentStatus::Failed { error } => (NodeStatus::Failed, error.clone()),
        AgentStatus::Closing | AgentStatus::Closed => (NodeStatus::Closed, String::new()),
    }
}

fn shlex_words(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut started = false;
    for ch in command.chars() {
        match (quote, ch) {
            (Some(open), c) if c == open => quote = None,
            (Some(_), c) => current.push(c),
            (None, '"' | '\'') => {
                quote = Some(ch);
                started = true;
            }
            (None, c) if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            (None, c) => {
                current.push(c);
                started = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if started {
        words.push(current);
    }
    Some(words)
}

fn may_mutate_files(event: &AgentEvent) -> bool {
    serde_json::from_str::<serde_json::Value>(event.payload.get()).is_ok_and(|p| {
        matches!(
            p["tool"].as_str(),
            Some(
                "Edit"
                    | "MultiEdit"
                    | "NotebookEdit"
                    | "Write"
                    | "apply_patch"
                    | "edit_file"
                    | "write_file"
                    | "exec"
                    | "Bash"
                    | "exec_command"
                    | "run_command"
            )
        )
    })
}
