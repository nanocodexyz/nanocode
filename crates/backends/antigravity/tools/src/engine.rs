use crate::files;
use crate::format::{
    Cron, Preview, TRUNCATE_LIMIT, duration_label, go_json, system_message, timestamp, truncate,
    validate, with_header,
};
use crate::sim::{Mutation, mutated};
use nanocode_process_contracts::{
    ExecCommand, ExecCommandResult, FileHost, OutputUnit, SessionEnvironment, ShellExecutor,
    WriteStdin,
};
use nanocode_sync::{Atom, Notify};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

#[cfg(not(target_family = "wasm"))]
pub type WebSearchFuture<'a> = Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>>;
#[cfg(target_family = "wasm")]
pub type WebSearchFuture<'a> = Pin<Box<dyn Future<Output = Result<String, String>> + 'a>>;

pub trait WebSearch: Send + Sync {
    fn search<'a>(&'a self, query: &'a str, domain: Option<&'a str>) -> WebSearchFuture<'a>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Output(String),
    Image { mime: &'static str, bytes: Vec<u8> },
    Pdf(Vec<u8>),
    Background(String),
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunOutput {
    Text(String),
    Image {
        text: String,
        mime: &'static str,
        bytes: Vec<u8>,
    },
    Pdf {
        text: String,
        bytes: Vec<u8>,
    },
}

#[derive(Clone)]
struct Message {
    high: bool,
    rendered: String,
    seen: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Running,
    Done,
    Canceled,
}

#[derive(Clone)]
enum Kind {
    Process,
    Timer { condition: Option<String> },
    Cron,
}

#[derive(Clone)]
struct Task {
    id: String,
    summary: String,
    description: String,
    started: SystemTime,
    progress: SystemTime,
    log: PathBuf,
    daemon: bool,
    kind: Kind,
    state: State,
    output: Preview,
    input: String,
}

#[derive(Clone, Default)]
struct Board {
    tasks: Vec<Arc<Task>>,
    messages: Vec<Message>,
    closed: bool,
}

impl Board {
    fn task(&mut self, id: &str) -> Option<&mut Task> {
        self.tasks
            .iter_mut()
            .find(|t| t.id == id)
            .map(Arc::make_mut)
    }

    fn urgent(&self) -> bool {
        self.messages.iter().any(|m| m.high)
    }
}

struct Session {
    conversation: String,
    brain: PathBuf,
    owner: String,
    board: Atom<Board>,
    commands: Atom<Option<Vec<i64>>>,
    notify: Notify,
}

struct Inner {
    shell: Arc<dyn ShellExecutor>,
    files: Arc<dyn FileHost>,
    workspace: PathBuf,
    app_data: PathBuf,
    web: Option<Arc<dyn WebSearch>>,
    sessions: Atom<BTreeMap<String, Arc<Session>>>,
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

const UNLIMITED: usize = 1 << 30;

fn now() -> SystemTime {
    nanocode_platform::system_time()
}

fn next_step() -> u128 {
    if mutated(Mutation::StepsRepeat) {
        1
    } else {
        u128::from_be_bytes(*nanocode_platform::uuid_v4().as_bytes())
    }
}

fn text<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn integer(args: &Value, key: &str) -> Option<i64> {
    args.get(key)
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|n| n as i64)))
}

fn flag(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn command_body(code: i32, output: &str) -> String {
    if output.is_empty() {
        format!("Command exited with code {code}.\n\nNo output from the command.")
    } else {
        format!("Command exited with code {code}.\n\nCommand output:\n{output}")
    }
}

fn ended(r: &ExecCommandResult) -> bool {
    if mutated(Mutation::FailedPollReleases) {
        r.exit_code.is_some() || r.session_id.is_none()
    } else {
        r.error.is_none() && r.exit_code.is_some()
    }
}

impl Session {
    fn new(conversation: &str, app_data: &Path) -> Self {
        let owner = if mutated(Mutation::OwnerIsConversation) {
            conversation.to_owned()
        } else {
            nanocode_platform::uuid_v4().to_string()
        };
        Self {
            conversation: conversation.to_owned(),
            brain: app_data.join("brain").join(conversation),
            owner,
            board: Atom::default(),
            commands: Atom::new(Some(Vec::new())),
            notify: Notify::new(),
        }
    }

    fn task_log(&self, step: u128) -> PathBuf {
        self.brain
            .join(format!(".system_generated/tasks/task-{step}.log"))
    }

    fn add_task(&self, task: Task) -> Result<(), String> {
        let task = Arc::new(task);
        let added = self.board.update(|b| {
            if b.closed {
                return false;
            }
            b.tasks.push(Arc::clone(&task));
            true
        });
        if added {
            Ok(())
        } else {
            Err("the agent closed while the task started".to_owned())
        }
    }

    fn with_task<T>(&self, id: &str, mut f: impl FnMut(&mut Task) -> T) -> Option<T> {
        self.board.try_update(|b| b.task(id).map(&mut f))
    }

    fn settle(&self, id: &str, state: State, high: bool, content: impl Fn(&Task) -> String) {
        let posted = self.board.update(|b| {
            let task = b.task(id).filter(|t| t.state == State::Running)?;
            let body = content(task);
            if state != State::Running {
                task.state = state;
                if state == State::Canceled && matches!(task.kind, Kind::Process) {
                    task.input.push('\x03');
                }
            }
            let priority = if high {
                "MESSAGE_PRIORITY_HIGH"
            } else {
                "MESSAGE_PRIORITY_LOW"
            };
            let rendered = format!(
                "[Message] timestamp={} sender={id} priority={priority} content={body}",
                timestamp(now())
            );
            for other in &mut b.tasks {
                if let Kind::Timer {
                    condition: Some(cond),
                } = &other.kind
                    && other.state == State::Running
                    && other.id != id
                    && (cond == "any" || cond == id)
                {
                    Arc::make_mut(other).state = State::Canceled;
                }
            }
            b.messages.push(Message {
                high,
                rendered,
                seen: false,
            });
            Some(high)
        });
        if posted == Some(true) {
            self.notify.notify_waiters();
        }
    }

    fn fire(&self, id: &str, content: &str, last: bool) {
        let state = if last { State::Done } else { State::Running };
        self.settle(id, state, true, |_| content.to_owned());
    }

    async fn write_stdin(
        &self,
        shell: &dyn ShellExecutor,
        shell_session: i32,
        input: String,
        wait_ms: u64,
    ) -> ExecCommandResult {
        shell
            .write_stdin(
                WriteStdin::new(shell_session, input, Some(wait_ms), Some(UNLIMITED))
                    .with_output_unit(OutputUnit::Chars)
                    .from_caller(self.owner.clone()),
            )
            .await
    }

    async fn tick(&self, id: &str, cron: Cron, prompt: String, limit: Option<u64>) {
        let mut iter = 0;
        loop {
            let Some(wait) = cron.next_after(now()) else {
                self.fire(id, "Cron schedule has no further runs.", true);
                return;
            };
            nanocode_platform::sleep(wait).await;
            if self.with_task(id, |t| t.state) != Some(State::Running) {
                return;
            }
            iter += 1;
            self.fire(id, &format!("{prompt} (iteration {iter})"), false);
            if limit.is_some_and(|l| iter >= l) {
                self.fire(
                    id,
                    &format!(
                        "Cron schedule completed after reaching its maximum of {iter} iterations."
                    ),
                    true,
                );
                return;
            }
        }
    }
}

impl Engine {
    pub fn new(
        shell: Arc<dyn ShellExecutor>,
        files: Arc<dyn FileHost>,
        workspace: PathBuf,
        app_data: PathBuf,
        web: Option<Arc<dyn WebSearch>>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                shell,
                files,
                workspace,
                app_data,
                web,
                sessions: Atom::default(),
            }),
        }
    }

    fn session(&self, conversation: &str) -> Arc<Session> {
        if let Some(s) = self.inner.sessions.read(|m| m.get(conversation).cloned()) {
            return s;
        }
        let fresh = Arc::new(Session::new(conversation, &self.inner.app_data));
        self.inner.sessions.update(|m| {
            Arc::clone(
                m.entry(conversation.to_owned())
                    .or_insert_with(|| Arc::clone(&fresh)),
            )
        })
    }

    pub async fn call(&self, conversation: &str, name: &str, args: &Value) -> Outcome {
        let session = self.session(conversation);
        self.outcome(&session, None, name, args, next_step()).await
    }

    pub async fn run(
        &self,
        environment: &SessionEnvironment,
        name: &str,
        args: &Value,
    ) -> Result<String, String> {
        self.run_output(environment, name, args)
            .await
            .map(|o| match o {
                RunOutput::Text(t)
                | RunOutput::Image { text: t, .. }
                | RunOutput::Pdf { text: t, .. } => t,
            })
    }

    pub async fn run_output(
        &self,
        environment: &SessionEnvironment,
        name: &str,
        args: &Value,
    ) -> Result<RunOutput, String> {
        let session = self.session(environment.session_id());
        let (step, created) = (next_step(), now());
        match self
            .outcome(&session, Some(environment), name, args, step)
            .await
        {
            Outcome::Output(body) => {
                let full = with_header(created, now(), &body);
                if name == "read_file" || full.len() <= TRUNCATE_LIMIT {
                    return Ok(RunOutput::Text(full));
                }
                let file = session
                    .brain
                    .join(format!(".system_generated/steps/{step}/output.txt"));
                let text = match self.inner.files.write(&file, &full).await {
                    Ok(()) => truncate(&full, Some(&file.to_string_lossy())),
                    Err(_) => truncate(&full, None),
                };
                Ok(RunOutput::Text(text))
            }
            Outcome::Image { mime, bytes } => Ok(RunOutput::Image {
                text: with_header(
                    created,
                    now(),
                    &format!("Showing binary file of type {mime}"),
                ),
                mime,
                bytes,
            }),
            Outcome::Pdf(bytes) => Ok(RunOutput::Pdf {
                text: with_header(
                    created,
                    now(),
                    "Showing binary file of type application/pdf",
                ),
                bytes,
            }),
            Outcome::Background(text) => Ok(RunOutput::Text(text)),
            Outcome::Error(e) => Err(e),
        }
    }

    async fn outcome(
        &self,
        session: &Arc<Session>,
        env: Option<&SessionEnvironment>,
        name: &str,
        args: &Value,
        step: u128,
    ) -> Outcome {
        if let Some(decl) = crate::declaration(name)
            && let Err(e) = validate(decl, args)
        {
            return Outcome::Error(format!("Encountered error in tool validation: {e}"));
        }
        let s = |k| text(args, k).unwrap_or_default();
        let f = self.inner.files.as_ref();
        let result = match name {
            "read_file" => files::read_file(
                f,
                &self.inner.workspace,
                s("Path"),
                integer(args, "StartLine"),
                integer(args, "EndLine"),
                integer(args, "ByteOffset"),
            )
            .await
            .map(|c| match c {
                files::FileContent::Text(t) => Outcome::Output(t),
                files::FileContent::Image { mime, bytes } => Outcome::Image { mime, bytes },
                files::FileContent::Pdf(bytes) => Outcome::Pdf(bytes),
            }),
            "write_file" => files::write_file(
                f,
                s("Path"),
                s("Content"),
                flag(args, "Overwrite"),
                flag(args, "Append"),
            )
            .await
            .map(Outcome::Output),
            "edit_file" => files::edit_file(f, s("Path"), s("Target"), s("Replacement"))
                .await
                .map(Outcome::Output),
            "run_command" => self.run_command(session, env, args, step).await,
            "manage_task" => Self::manage_task(session, args),
            "schedule" => self.schedule(session, args, step).await,
            "search_web" => match &self.inner.web {
                Some(web) => web
                    .search(s("query"), text(args, "domain").filter(|d| !d.is_empty()))
                    .await
                    .map(Outcome::Output),
                None => Err("no summary returned from GenerateContent".to_owned()),
            },
            "ask_question" => {
                let count = args
                    .get("questions")
                    .and_then(Value::as_array)
                    .map_or(1, |q| q.len().max(1));
                Ok(Outcome::Output(
                    (1..=count)
                        .map(|i| format!("A{i}: "))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ))
            }
            _ => Err(format!("unknown tool {name:?}")),
        };
        result
            .unwrap_or_else(|e| Outcome::Error(format!("Encountered error in tool execution: {e}")))
    }

    async fn run_command(
        &self,
        session: &Arc<Session>,
        env: Option<&SessionEnvironment>,
        args: &Value,
        step: u128,
    ) -> Result<Outcome, String> {
        let command = text(args, "CommandLine").unwrap_or_default().to_owned();
        let summary = text(args, "toolSummary").unwrap_or_default().to_owned();
        let wait = u64::try_from(
            integer(args, "WaitMsBeforeAsync")
                .unwrap_or(500)
                .clamp(500, 10_000),
        )
        .unwrap_or(500);
        let ws = &self.inner.workspace;
        let started = nanocode_platform::now();
        let id = format!("{}/task-{step}", session.conversation);
        let mut req = ExecCommand::new(
            command.clone(),
            Some(ws.to_string_lossy().into_owned()),
            None,
            Some(false),
            true,
            Some(wait),
            Some(UNLIMITED),
        )
        .with_output_unit(OutputUnit::Chars)
        .from_caller(session.owner.clone())
        .with_task(id.clone());
        if let Some(env) = env
            && !mutated(Mutation::EnvironmentDropped)
        {
            req = req.with_session(env.clone());
        }
        let mut result = self.inner.shell.execute(req, ws).await;
        let owned = result.session_id.filter(|_| result.exit_code.is_none());
        if let Some(sid) = owned {
            let ok = session.commands.update(|c| match c {
                Some(list) => {
                    list.push(sid);
                    true
                }
                None => mutated(Mutation::CloseForgetsLateCommand),
            });
            if !ok {
                self.inner
                    .shell
                    .terminate(sid, Some(session.owner.clone()))
                    .await;
                return Err("the agent closed while the command started".to_owned());
            }
        }
        let mut output = result.output.clone();
        while let (None, Some(sid)) = (result.exit_code, result.session_id) {
            let elapsed =
                u64::try_from(nanocode_platform::elapsed(started).as_millis()).unwrap_or(u64::MAX);
            if elapsed >= wait {
                break;
            }
            result = session
                .write_stdin(
                    self.inner.shell.as_ref(),
                    i32::try_from(sid).unwrap_or_default(),
                    String::new(),
                    wait - elapsed,
                )
                .await;
            output.push_str(&result.output);
        }
        if let Some(sid) = owned
            && ended(&result)
        {
            session.commands.update(|c| {
                if let Some(list) = c {
                    list.retain(|x| *x != sid);
                }
            });
        }
        match (result.exit_code, result.session_id) {
            (Some(code), _) => {
                if let Some(err) = result.error.filter(|_| output.is_empty()) {
                    return Err(err);
                }
                Ok(Outcome::Output(command_body(code, &output)))
            }
            (None, None) => Err(result
                .error
                .unwrap_or_else(|| "command failed to start".to_owned())),
            (None, Some(sid)) => {
                let sid = i32::try_from(sid).unwrap_or_default();
                let log = session.task_log(step);
                let _ = self.inner.files.write(&log, &output).await;
                let mut preview = Preview::default();
                preview.push(&output);
                let shown = preview.render(None);
                let at = now();
                session.add_task(Task {
                    id: id.clone(),
                    summary,
                    description: command,
                    started: at,
                    progress: at,
                    log: log.clone(),
                    daemon: flag(args, "IsDaemon"),
                    kind: Kind::Process,
                    state: State::Running,
                    output: preview,
                    input: String::new(),
                })?;
                let (engine, follower, task) = (self.clone(), Arc::clone(session), id.clone());
                nanocode_platform::spawn(async move { engine.follow(&follower, task, sid).await });
                let mut text = format!(
                    "Tool is running as a background task with task id: {id}\nTask logs are available at: file://{}",
                    log.display()
                );
                if !output.is_empty() {
                    let _ = write!(text, "\nLog output:\n{shown}");
                }
                Ok(Outcome::Background(text))
            }
        }
    }

    async fn follow(&self, session: &Session, id: String, sid: i32) {
        loop {
            if session.commands.read(Option::is_none) && !mutated(Mutation::CloseKeepsPolling) {
                return;
            }
            let pending = session
                .with_task(&id, |t| std::mem::take(&mut t.input))
                .unwrap_or_default();
            let result = session
                .write_stdin(self.inner.shell.as_ref(), sid, pending, 250)
                .await;
            let chunk = &result.output;
            let log = session.with_task(&id, |t| {
                if !chunk.is_empty() {
                    t.output.push(chunk);
                    t.progress = now();
                }
                t.log.clone()
            });
            if let Some(log) = &log
                && !chunk.is_empty()
            {
                if mutated(Mutation::LogRewritten) {
                    let mut whole = self
                        .inner
                        .files
                        .read(log)
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    whole.push_str(chunk);
                    let _ = self.inner.files.write(log, &whole).await;
                } else {
                    let _ = self.inner.files.append(log, chunk).await;
                }
            }
            if result.exit_code.is_none() && result.session_id.is_some() {
                continue;
            }
            if ended(&result) {
                session.commands.update(|c| {
                    if let Some(list) = c {
                        list.retain(|x| *x != i64::from(sid));
                    }
                });
            }
            let code = result.exit_code.unwrap_or(-1);
            session.settle(&id, State::Done, true, |task| {
                format!(
                    "Task id \"{id}\" finished with result:\n{}\nLog: file://{}",
                    command_body(code, &task.output.render(None)),
                    task.log.display()
                )
            });
            return;
        }
    }

    async fn schedule(
        &self,
        session: &Arc<Session>,
        args: &Value,
        step: u128,
    ) -> Result<Outcome, String> {
        let prompt = text(args, "Prompt").unwrap_or_default().to_owned();
        let duration = integer(args, "DurationSeconds");
        let cron = text(args, "CronExpression").filter(|c| !c.trim().is_empty());
        let id = format!("{}/task-{step}", session.conversation);
        let log = session.task_log(step);
        let _ = self.inner.files.write(&log, "").await;
        let at = now();
        let make = |summary, description, daemon, kind| Task {
            id: id.clone(),
            summary,
            description,
            started: at,
            progress: at,
            log: log.clone(),
            daemon,
            kind,
            state: State::Running,
            output: Preview::default(),
            input: String::new(),
        };
        match (duration, cron) {
            (Some(secs), None) => {
                let secs = u64::try_from(secs.max(0)).unwrap_or_default();
                let label = duration_label(secs);
                let condition = text(args, "TimerCondition")
                    .filter(|c| !c.is_empty() && *c != "never")
                    .map(str::to_owned);
                session.add_task(make(
                    format!("{label} timer"),
                    format!("Timer: {label}, Prompt: {prompt}"),
                    false,
                    Kind::Timer { condition },
                ))?;
                let (timer, sender) = (Arc::clone(session), id.clone());
                nanocode_platform::spawn(async move {
                    nanocode_platform::sleep(Duration::from_secs(secs)).await;
                    timer.fire(&sender, &prompt, true);
                });
            }
            (None, Some(expr)) => {
                let parsed = Cron::parse(expr)?;
                let limit = integer(args, "MaxIterations").and_then(|l| u64::try_from(l).ok());
                session.add_task(make(
                    format!("cron ({})", parsed.label()),
                    format!("Cron: {expr}, Prompt: {prompt}"),
                    flag(args, "IsDaemon"),
                    Kind::Cron,
                ))?;
                let (ticker, sender) = (Arc::clone(session), id.clone());
                nanocode_platform::spawn(async move {
                    ticker.tick(&sender, parsed, prompt, limit).await
                });
            }
            _ => {
                return Err(
                    "exactly one of DurationSeconds or CronExpression must be set".to_owned(),
                );
            }
        }
        Ok(Outcome::Background(format!(
            "Tool is running as a background task with task id: {id}\nTask logs are available at: file://{}",
            log.display()
        )))
    }

    fn manage_task(session: &Session, args: &Value) -> Result<Outcome, String> {
        let action = text(args, "Action").unwrap_or_default();
        if action == "list" {
            return Ok(Outcome::Output(list(session)));
        }
        if !matches!(action, "status" | "kill" | "send_input") {
            return Err(format!("unknown action {action:?}"));
        }
        let id = text(args, "TaskId")
            .ok_or_else(|| format!("TaskId is required for action {action:?}"))?;
        let prefix = format!("{}/task-", session.conversation);
        if !id
            .strip_prefix(&prefix)
            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err(format!("invalid task ID format: {id:?}"));
        }
        let task = session
            .board
            .read(|b| b.tasks.iter().find(|t| t.id == id).cloned())
            .ok_or_else(|| format!("task not found: {id:?}"))?;
        match action {
            "status" => {
                let status = match task.state {
                    State::Running => "RUNNING",
                    State::Done => "DONE",
                    State::Canceled => "CANCELLED",
                };
                let mut out = format!(
                    "Task: {id}\nStatus: {status}\nLog: file://{}\n",
                    task.log.display()
                );
                if !task.output.is_empty() {
                    let quiet = now()
                        .duration_since(task.progress)
                        .unwrap_or_default()
                        .as_secs();
                    let _ = write!(
                        out,
                        "Log output:\n{}\n\nLast progress: {quiet}s ago\n",
                        task.output.render(None)
                    );
                }
                Ok(Outcome::Output(out))
            }
            "send_input" => {
                let input =
                    text(args, "Input").ok_or("Input is required for action \"send_input\"")?;
                if task.state != State::Running || !matches!(task.kind, Kind::Process) {
                    return Err(format!("task {id:?} is not running"));
                }
                session.with_task(id, |t| t.input.push_str(input));
                Ok(Outcome::Output(format!("Input sent to task \"{id}\".")))
            }
            _ => {
                session.settle(id, State::Canceled, false, |task| {
                    format!(
                        "Task id \"{id}\" was canceled with result:\nTool execution was canceled\nLog: file://{}",
                        task.log.display()
                    )
                });
                Ok(Outcome::Output(format!("Task \"{id}\" cancelled.")))
            }
        }
    }

    pub fn take_notices(&self, conversation: &str) -> Vec<String> {
        let Some(s) = self.inner.sessions.read(|m| m.get(conversation).cloned()) else {
            return Vec::new();
        };
        s.board
            .update(|b| {
                let (ready, mut waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut b.messages)
                    .into_iter()
                    .partition(|m| m.high || m.seen);
                for m in &mut waiting {
                    m.seen = true;
                }
                b.messages = waiting;
                ready
            })
            .into_iter()
            .map(|m| system_message(&m.rendered))
            .collect()
    }

    pub fn busy(&self, conversation: &str) -> bool {
        self.inner
            .sessions
            .read(|m| m.get(conversation).cloned())
            .is_some_and(|s| {
                s.board.read(|b| {
                    b.urgent()
                        || b.tasks
                            .iter()
                            .any(|t| t.state == State::Running && !t.daemon)
                })
            })
    }

    pub async fn noticed(&self, conversation: &str) {
        let session = self.session(conversation);
        loop {
            let notified = session.notify.notified();
            if session.board.read(Board::urgent) {
                return;
            }
            notified.await;
        }
    }

    pub async fn close(&self, conversation: &str) {
        let Some(session) = self.inner.sessions.update(|m| m.remove(conversation)) else {
            return;
        };
        session.board.update(|b| {
            b.closed = true;
            for t in &mut b.tasks {
                if t.state == State::Running {
                    Arc::make_mut(t).state = State::Canceled;
                }
            }
        });
        if mutated(Mutation::CloseEndsWholeShell) {
            self.inner.shell.terminate_all().await;
            return;
        }
        for sid in session.commands.update(Option::take).unwrap_or_default() {
            self.inner
                .shell
                .terminate(sid, Some(session.owner.clone()))
                .await;
        }
    }
}

fn list(session: &Session) -> String {
    let running: Vec<_> = session
        .board
        .read(|b| b.tasks.clone())
        .into_iter()
        .filter(|t| t.state == State::Running)
        .map(|t| {
            let tool = if matches!(t.kind, Kind::Process) {
                "run_command"
            } else {
                "schedule"
            };
            let mut fields = vec![
                ("taskId", json!(t.id)),
                ("toolName", json!(tool)),
                ("toolSummary", json!(t.summary)),
                ("description", json!(t.description)),
                ("startTime", json!(timestamp(t.started))),
                ("logUri", json!(format!("file://{}", t.log.display()))),
            ];
            if t.daemon {
                fields.push(("isDaemon", json!(true)));
            }
            let body: Vec<_> = fields
                .into_iter()
                .map(|(k, v)| format!("{}:{}", go_json(&json!(k)), go_json(&v)))
                .collect();
            format!("{{{}}}", body.join(","))
        })
        .collect();
    if running.is_empty() {
        "No background tasks are currently running.".to_owned()
    } else {
        format!(
            "You have {} background task(s) currently running:\n[{}]",
            running.len(),
            running.join(",")
        )
    }
}
