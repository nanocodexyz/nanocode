use crate::{
    agent::Steer,
    tools::{
        BashExecution, BashExecutor, BashRequest, BashResult, ClaudeBash,
        bash::{
            DEFAULT_BACKGROUND_TIMEOUT_MS, KILLED_LINE, MAX_BACKGROUND_TIMEOUT_MS, MAX_TIMEOUT_MS,
            exited_line,
        },
    },
};
use nanocode_agent_core::{Agent, PromptRequest, WeakAgent};
use nanocode_io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use nanocode_process_contracts::{ForegroundExecutor, LastActivity, OutputSink};
use nanocode_sync::{Atom, Signal, Slot, mpsc, oneshot, watch};
use nanocode_tool_host::{
    SessionEnvironment, Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput, ToolResult,
    ToolsBuilder, contract::RunningTask,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::Duration,
};
const STALL_POLL: Duration = Duration::from_secs(5);
const STALL_SILENCE: Duration = Duration::from_secs(45);
const STALL_TAIL_BYTES: u64 = 1024;
const DEADLINE_NOTE: &str = "If the work in progress still needs it, start it again with `run_in_background` and a longer `timeout` if allowed, or resume from its saved progress. Either way, report that it was stopped.";
const OUTPUT_CAP_BYTES: u64 = 5 * 1024 * 1024 * 1024;
const OUTPUT_CAP_MARKER: &str = " [output truncated: exceeded 5GB disk cap] ";
const ENDS_WITH_TURN: &str = "If it exits while you are still working you will be notified, but it is terminated when you give your final response and no notification can follow that \u{2014} so do not end your turn to wait for it; if you need its result, wait for it before giving your final response.";
const REPORTED: &str = "Its end is reported with its exit status and last output: an exec or wait call that is waiting when it finishes returns then, and otherwise the next one reports it.";
const TASK_ID_ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
const SHELL_SIGNAL_STATUS: i32 = 128;
const TIMED_OUT_STATUS: i32 = SHELL_SIGNAL_STATUS + 15;
const ERROR_CHARS: usize = 10_000;
const ERROR_CHARS_SLACK: usize = 1_024;
type Outcome = Result<BashResult, String>;
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
#[repr(u8)]
enum Phase {
    Foreground,
    Background,
    Delivered,
}
struct AtomicPhase(AtomicU8);
impl AtomicPhase {
    const fn new() -> Self {
        Self(AtomicU8::new(Phase::Foreground as u8))
    }
    const fn decode(phase: u8) -> Phase {
        match phase {
            0 => Phase::Foreground,
            1 => Phase::Background,
            _ => Phase::Delivered,
        }
    }
    fn get(&self) -> Phase {
        Self::decode(self.0.load(Ordering::SeqCst))
    }
    fn advance(&self, phase: Phase) -> Phase {
        Self::decode(self.0.fetch_max(phase as u8, Ordering::SeqCst))
    }
}
struct Job {
    result: watch::Receiver<Option<Outcome>>,
    finished: Arc<Signal>,
    abort: nanocode_executor::AbortHandle,
    phase: AtomicPhase,
    expired: Arc<AtomicBool>,
    capped: Arc<Signal>,
    written: Arc<Signal>,
    activity: Arc<LastActivity>,
    id: String,
    command: String,
    label: String,
    call_id: Option<String>,
    owner: Option<String>,
    output: Option<PathBuf>,
    oom_kills: Option<u64>,
    notice: Slot<String>,
}
impl Job {
    fn is_background_active(&self) -> bool {
        self.phase.get() == Phase::Background
            && (self.result.borrow().is_some() || !self.abort.is_finished())
    }
    fn status(&self) -> &'static str {
        match &*self.result.borrow() {
            _ if self.expired.load(Ordering::SeqCst) || self.capped.is_fired() => "killed",
            Some(Ok(result)) if result.exit_code == 0 => "completed",
            Some(_) => "failed",
            None if self.abort.is_finished() => "killed",
            None => "running",
        }
    }
    fn notification(
        &self,
        status: Option<&str>,
        summary: &str,
        body: &str,
        trailing: &str,
    ) -> String {
        let label = self
            .label
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let summary = format!("Background command \"{label}\" {summary}");
        let output = self.output.as_ref().map(|p| p.display().to_string());
        let mut text = "<task-notification>".to_owned();
        for (tag, value) in [
            ("task-id", Some(self.id.as_str())),
            ("tool-use-id", self.call_id.as_deref()),
            ("output-file", output.as_deref()),
            ("status", status),
            ("summary", Some(summary.as_str())),
        ] {
            if let Some(value) = value.filter(|v| !v.is_empty()) {
                text.push_str(&format!("\n<{tag}>{value}</{tag}>"));
            }
        }
        text.push_str(body);
        text.push_str("\n</task-notification>");
        text.push_str(trailing);
        text
    }
    async fn completion_notification(&self, outcome: &Outcome) -> String {
        let ending = self.ending(outcome).await;
        if self.expired.load(Ordering::SeqCst) {
            return self.notification(
                Some("killed"),
                "was stopped after reaching its background time limit",
                &format!("\n<note>{DEADLINE_NOTE}</note>"),
                &ending,
            );
        }
        if self.capped.is_fired() {
            return self.notification(Some("killed"), "was stopped", "", &ending);
        }
        let (status, summary) = match outcome {
            Ok(result) if result.exit_code == 0 => {
                ("completed", "completed (exit code 0)".to_owned())
            }
            Ok(result) => (
                "failed",
                match signal_name(result.exit_code) {
                    Some(sig) => format!(
                        "failed with exit code {}, a shell's status for a command that {sig} ended",
                        result.exit_code
                    ),
                    None => format!("failed with exit code {}", result.exit_code),
                },
            ),
            Err(_) => ("failed", "failed".to_owned()),
        };
        self.notification(Some(status), &summary, "", &ending)
    }
    fn exit_line(&self) -> String {
        let killed = self.expired.load(Ordering::SeqCst) || self.capped.is_fired();
        match &*self.result.borrow() {
            Some(Ok(r)) if !killed => format!("\n{}\n", exited_line(&r.exit_code.to_string())),
            Some(Err(_)) if !killed => format!("\n{}\n", exited_line("unknown")),
            _ => format!("\n{KILLED_LINE}\n"),
        }
    }
    async fn close_output(&self) {
        let Some(path) = &self.output else {
            return;
        };
        let line = self.exit_line();
        let res = match nanocode_executor::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .await
        {
            Ok(mut file) => file.write_all(line.as_bytes()).await,
            Err(error) => Err(error),
        };
        if let Err(error) = res {
            nanocode_trace::debug!(%error, task_id = %self.id, "background Bash output file did not take its exit line");
        }
    }
    async fn memory_kills(&self) -> Option<String> {
        let (before, after) = (self.oom_kills?, oom_kills().await?);
        (after > before).then(|| format!(
            "The kernel killed {} process(es) in this machine's memory group for lack of memory while the command ran: oom_kill in memory.events went from {before} to {after}.",
            after - before
        ))
    }
    async fn ending(&self, outcome: &Outcome) -> String {
        let mut text = String::new();
        let killed = matches!(outcome, Ok(r) if signal_name(r.exit_code) == Some("SIGKILL"));
        match self.memory_kills().await {
            Some(kills) => text.push_str(&format!("\n{kills}")),
            None if killed && self.oom_kills.is_none() => text.push_str(
                "\nThe kernel also sends SIGKILL to a process when memory runs out; this machine's memory events cannot be read, so whether that happened here is a guess.",
            ),
            None => {}
        }
        let Some(path) = &self.output else {
            return text;
        };
        let Ok(metadata) = nanocode_executor::fs::metadata(path).await else {
            return text;
        };
        let Some(tail) = tail(path, metadata.len()).await else {
            return text;
        };
        let closing = self.exit_line();
        let (tail, size) = match tail.strip_suffix(closing.as_str()) {
            Some(output) => (output, metadata.len().saturating_sub(closing.len() as u64)),
            None => (tail.as_str(), metadata.len()),
        };
        let (lines, cut) = match tail.split_once('\n') {
            Some((_, lines)) if metadata.len() > STALL_TAIL_BYTES => (lines, true),
            _ => (tail, metadata.len() > STALL_TAIL_BYTES),
        };
        if lines.trim().is_empty() {
            text.push_str("\nThe command printed nothing.");
        } else if cut {
            text.push_str(&format!(
                "\nLast output (the end of {size} bytes, all in the output file):\n{}",
                lines.trim_end()
            ));
        } else {
            text.push_str(&format!("\nOutput:\n{}", lines.trim_end()));
        }
        text
    }
}
fn signal_name(exit_code: i32) -> Option<&'static str> {
    Some(match exit_code.checked_sub(SHELL_SIGNAL_STATUS)? {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        6 => "SIGABRT",
        8 => "SIGFPE",
        9 => "SIGKILL",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        _ => return None,
    })
}
async fn oom_kills() -> Option<u64> {
    nanocode_platform::spawn_blocking(|| {
        let group = std::fs::read_to_string("/proc/self/cgroup")
            .ok()?
            .lines()
            .find_map(|l| l.strip_prefix("0::").map(str::to_owned))?;
        std::fs::read_to_string(format!("/sys/fs/cgroup{group}/memory.events"))
            .ok()?
            .lines()
            .find_map(|l| l.strip_prefix("oom_kill "))?
            .trim()
            .parse()
            .ok()
    })
    .await
    .ok()?
}
struct Finished(Arc<Signal>);
impl Drop for Finished {
    fn drop(&mut self) {
        self.0.fire();
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        self.abort.abort();
    }
}
struct TaskSink {
    file: Option<mpsc::UnboundedSender<Vec<u8>>>,
    activity: Arc<LastActivity>,
}
impl OutputSink for TaskSink {
    fn write(&self, bytes: &[u8]) {
        self.activity.touch();
        if let Some(file) = &self.file {
            let _ = file.send(bytes.to_vec());
        }
    }
}
async fn output_file(
    session: &str,
    id: &str,
    capped: Arc<Signal>,
) -> Option<(PathBuf, mpsc::UnboundedSender<Vec<u8>>, Arc<Signal>)> {
    let dir = std::env::temp_dir()
        .join("nanocode")
        .join(session)
        .join("tasks");
    let mut builder = nanocode_executor::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(&dir).await.ok()?;
    let path = dir.join(format!("{id}.output"));
    let mut file = nanocode_executor::fs::File::create(&path).await.ok()?;
    let (sender, mut chunks) = mpsc::unbounded_channel::<Vec<u8>>();
    let written = Arc::new(Signal::new());
    let done = Arc::clone(&written);
    drop(nanocode_platform::spawn_task(async move {
        let mut total = 0_u64;
        while let Some(chunk) = chunks.recv().await {
            total = total.saturating_add(chunk.len() as u64);
            let over = total > OUTPUT_CAP_BYTES;
            let bytes = if over {
                OUTPUT_CAP_MARKER.as_bytes()
            } else {
                &chunk
            };
            if file.write_all(bytes).await.is_err() || over {
                if over {
                    capped.fire();
                }
                break;
            }
        }
        let _ = file.flush().await;
        done.fire();
    }));
    Some((path, sender, written))
}
async fn stall(jobs: &Arc<Jobs>, job: &Job, binding: &Binding) {
    let Some(path) = &job.output else {
        return;
    };
    let (mut size, mut quiet) = (0, nanocode_platform::now());
    loop {
        nanocode_platform::sleep(STALL_POLL).await;
        let Ok(meta) = nanocode_executor::fs::metadata(path).await else {
            continue;
        };
        if meta.len() > size {
            size = meta.len();
            quiet = nanocode_platform::now();
            continue;
        }
        if nanocode_platform::elapsed(quiet) < STALL_SILENCE {
            continue;
        }
        let Some(tail) = tail(path, meta.len()).await else {
            continue;
        };
        if !prompting(&tail) {
            quiet = nanocode_platform::now();
            continue;
        }
        let text = job.notification(
            None,
            "appears to be waiting for interactive input",
            "",
            &format!(
                "\nLast output:\n{}\n\nThe command is likely blocked on an interactive prompt. Stop this task and re-run with piped input (e.g., `echo y | command`) or a non-interactive flag if one exists.",
                tail.trim_end()
            ),
        );
        let (jobs, binding, id) = (Arc::clone(jobs), binding.clone(), job.id.clone());
        drop(nanocode_platform::spawn_task(async move {
            let delivered = jobs.deliver(&binding, &id, text).await;
            jobs.noted(delivered);
        }));
        return;
    }
}
async fn head(path: &Path, bytes: usize) -> Option<String> {
    let mut read = Vec::new();
    nanocode_executor::fs::File::open(path)
        .await
        .ok()?
        .take(bytes as u64)
        .read_to_end(&mut read)
        .await
        .ok()?;
    Some(String::from_utf8_lossy(&read).into_owned())
}
fn timed_out_after(timeout: Duration) -> String {
    let ms = timeout.as_millis();
    if ms < 60_000 {
        return format!("{}s", ms / 1000);
    }
    let (m, s) = (ms / 60_000, (ms % 60_000 + 500) / 1000);
    if s == 60 {
        format!("{}m 0s", m + 1)
    } else {
        format!("{m}m {s}s")
    }
}
async fn tail(path: &Path, size: u64) -> Option<String> {
    let mut file = nanocode_executor::fs::File::open(path).await.ok()?;
    file.seek(std::io::SeekFrom::Start(
        size.saturating_sub(STALL_TAIL_BYTES),
    ))
    .await
    .ok()?;
    let mut bytes = Vec::new();
    file.take(STALL_TAIL_BYTES)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    Some(without_escapes(&String::from_utf8_lossy(&bytes)))
}
fn without_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if chars.next_if_eq(&'[').is_some() {
                while chars.next().is_some_and(|c| !('@'..='~').contains(&c)) {}
            }
            continue;
        }
        out.push(ch);
    }
    out
}
fn prompting(tail: &str) -> bool {
    let line = tail
        .trim_end()
        .rsplit('\n')
        .next()
        .unwrap_or_default()
        .to_lowercase();
    let question = line.trim_end_matches(' ').ends_with('?')
        && ["do you", "would you", "shall i", "are you sure", "ready to"]
            .iter()
            .any(|phrase| {
                line.match_indices(phrase).any(|(at, _)| {
                    !line[..at]
                        .chars()
                        .next_back()
                        .is_some_and(char::is_alphanumeric)
                        && !line[at + phrase.len()..]
                            .chars()
                            .next()
                            .is_some_and(char::is_alphanumeric)
                })
            });
    question
        || [
            "(y/n)",
            "[y/n]",
            "(yes/no)",
            "press any key",
            "press enter",
            "continue?",
            "overwrite?",
        ]
        .iter()
        .any(|p| line.contains(p))
}
fn whole_duration(ms: u64) -> String {
    let m = ms / 60_000;
    match (m / 60, m % 60) {
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h {m}m"),
    }
}
#[derive(Clone, Copy)]
enum Watch {
    Notified,
    EndsWithTurn,
    Reported,
}
fn background_limit(ms: u64) -> String {
    if ms.is_multiple_of(60_000) {
        whole_duration(ms)
    } else {
        format!("{ms} ms")
    }
}
fn started(
    id: &str,
    output: Option<&Path>,
    timed_out: Option<Duration>,
    limit: u64,
    watch: Watch,
) -> String {
    let written = output.map_or_else(String::new, |p| {
        format!(" Output is being written to: {}.", p.display())
    });
    let mut parts = vec![
        match timed_out {
            Some(t) => format!(
                "Command did not complete within its {}s timeout and was moved to the background (ID: {id}).{written}",
                t.as_secs_f64().round().max(1.0)
            ),
            None => format!("Command running in background with ID: {id}.{written}"),
        },
        match watch {
            Watch::Notified => "You will be notified when it completes.",
            Watch::EndsWithTurn => ENDS_WITH_TURN,
            Watch::Reported => REPORTED,
        }
        .to_owned(),
    ];
    match watch {
        Watch::Notified if timed_out.is_some() => parts.push(format!(
            "If it is still running after {} in the background, it will be stopped and you will be notified.",
            whole_duration(limit)
        )),
        Watch::Reported => {
            parts.push(format!(
                "If it is still running after {} in the background, it will be stopped, which is reported the same way.",
                background_limit(limit)
            ));
            if limit < MAX_BACKGROUND_TIMEOUT_MS {
                parts.push(format!(
                    "A command that needs longer must be started with `run_in_background` and a `timeout` of up to {MAX_BACKGROUND_TIMEOUT_MS} ms ({}).",
                    whole_duration(MAX_BACKGROUND_TIMEOUT_MS)
                ));
            }
        }
        Watch::Notified | Watch::EndsWithTurn => {}
    }
    if output.is_some() {
        parts.push("To check interim output, use Read on that file path.".to_owned());
    }
    parts.join(" ")
}
#[derive(Clone, Default)]
struct Entries {
    closed: bool,
    jobs: BTreeMap<String, Arc<Job>>,
}
#[derive(Clone, Copy)]
pub(super) enum Delivery {
    Prompted,
    Held,
    Merged,
    EndsWithTurn,
}
#[derive(Clone)]
struct Binding {
    agent: WeakAgent,
    steer: Steer,
    delivery: Delivery,
}
#[derive(Default)]
pub(super) struct Jobs {
    entries: Atom<Entries>,
    round: Atom<Vec<String>>,
    agent: Atom<Option<Binding>>,
    owners: Atom<BTreeMap<String, String>>,
    subagents: Option<Subagents>,
    ended: watch::Sender<u64>,
    delivered: AtomicU64,
}
struct Subagents {
    list: Arc<dyn Tool>,
    close: Arc<dyn Tool>,
}
impl Jobs {
    fn running(&self, from: Phase) -> Vec<RunningTask> {
        self.entries.read(|e| {
            e.jobs
                .values()
                .filter(|j| j.status() == "running" && j.phase.get() >= from)
                .map(|j| RunningTask {
                    id: j.id.clone(),
                    label: j.label.clone(),
                    silent_for: j.activity.silent_for(),
                })
                .collect()
        })
    }
    pub(super) fn with_subagents(tools: &[Arc<dyn Tool>]) -> Self {
        let named = |name: &str| {
            tools
                .iter()
                .find(|t| t.definition().name() == name)
                .cloned()
        };
        Self {
            subagents: named("list_agents")
                .zip(named("close_agent"))
                .map(|(list, close)| Subagents { list, close }),
            ..Self::default()
        }
    }
    pub(super) fn bind(&self, agent: &Agent, steer: &Steer, delivery: Delivery) {
        let binding = Binding {
            agent: agent.downgrade(),
            steer: Arc::clone(steer),
            delivery,
        };
        self.agent.update(|bound| *bound = Some(binding.clone()));
    }
    pub(super) fn reap(&self) {
        for job in self
            .entries
            .read(|e| e.jobs.values().cloned().collect::<Vec<_>>())
        {
            if job.phase.get() >= Phase::Background && job.status() == "running" {
                job.abort.abort();
            }
        }
    }
    pub(super) fn hold(
        self: &Arc<Self>,
        mut steered: watch::Receiver<u64>,
    ) -> impl Future<Output = ()> + Send + use<> {
        let mut ended = self.ended.subscribe();
        let delivered = self.delivered.load(Ordering::SeqCst);
        let jobs = Arc::clone(self);
        async move {
            loop {
                let changed = jobs.delivered.load(Ordering::SeqCst) != delivered;
                let notices = jobs.round_notices();
                if !notices.is_empty() {
                    if let Some(binding) = jobs.agent.read(Clone::clone) {
                        for notice in notices {
                            if !(binding.steer)(crate::notification::reminder(&notice)).await {
                                nanocode_trace::debug!(
                                    "background Bash notification found no running turn"
                                );
                            }
                        }
                    }
                    return;
                }
                if changed || !(jobs.any_background(|_| true) || jobs.round.read(|n| !n.is_empty()))
                {
                    return;
                }
                nanocode_sync::select! {
                    result = ended.changed() => { if result.is_err() { return; } },
                    _ = steered.changed() => return,
                }
            }
        }
    }
    pub(super) fn round_notices(&self) -> Vec<String> {
        self.round.update(std::mem::take)
    }
    fn any_background(&self, pred: impl Fn(&Job) -> bool) -> bool {
        self.entries
            .read(|e| e.jobs.values().any(|j| j.is_background_active() && pred(j)))
    }
    async fn deliver(&self, binding: &Binding, id: &str, text: String) -> bool {
        let delivered = match binding.delivery {
            Delivery::EndsWithTurn => (binding.steer)(text).await,
            Delivery::Held => (binding.steer)(crate::notification::reminder(&text)).await,
            Delivery::Merged => {
                self.round.update(|n| n.push(text.clone()));
                true
            }
            Delivery::Prompted => match binding.agent.upgrade() {
                Some(agent) => match agent.route_prompt_request(PromptRequest::new(text)).await {
                    Ok(_) => true,
                    Err(error) => {
                        nanocode_trace::warn!(%error, task_id = %id, "background Bash notification did not reach the agent");
                        false
                    }
                },
                None => false,
            },
        };
        if !delivered && !matches!(binding.delivery, Delivery::Prompted) {
            nanocode_trace::debug!(task_id = %id, "background Bash notification found no running turn");
        }
        delivered
    }
    fn noted(&self, delivered: bool) {
        if delivered {
            self.delivered.fetch_add(1, Ordering::SeqCst);
        }
        self.ended.send_modify(|ended| *ended += 1);
    }
    fn watch(self: &Arc<Self>, job: Arc<Job>) -> Watch {
        let Some(binding) = self.agent.read(Clone::clone) else {
            let watch = if job.call_id.as_deref().is_none_or(|c| c.contains("/code-")) {
                Watch::Reported
            } else {
                Watch::Notified
            };
            let (jobs, result, written, job) = (
                Arc::downgrade(self),
                job.result.clone(),
                Arc::clone(&job.written),
                Arc::downgrade(&job),
            );
            drop(nanocode_platform::spawn_task(async move {
                let outcome = settled(result).await;
                written.wait().await;
                let Some(job) = job.upgrade() else {
                    return;
                };
                job.close_output().await;
                if job.result.borrow().is_none() {
                    return;
                }
                job.notice.put(job.completion_notification(&outcome).await);
                if let Some(jobs) = jobs.upgrade() {
                    jobs.ended.send_modify(|ended| *ended += 1);
                }
            }));
            return watch;
        };
        let watch = match binding.delivery {
            Delivery::EndsWithTurn => Watch::EndsWithTurn,
            Delivery::Prompted | Delivery::Held | Delivery::Merged => Watch::Notified,
        };
        let jobs = Arc::clone(self);
        drop(nanocode_platform::spawn_task(async move {
            let finished = async {
                let outcome = settled(job.result.clone()).await;
                job.written.wait().await;
                job.close_output().await;
                outcome
            };
            let mut finished = std::pin::pin!(finished);
            let outcome = nanocode_sync::select! {
                outcome = &mut finished => outcome,
                () = stall(&jobs, &job, &binding) => finished.await,
            };
            if job.result.borrow().is_none() || job.phase.get() == Phase::Delivered {
                jobs.noted(false);
                return;
            }
            let text = job.completion_notification(&outcome).await;
            let delivered = jobs.deliver(&binding, &job.id, text).await;
            job.phase.advance(Phase::Delivered);
            jobs.noted(delivered);
        }));
        watch
    }
    fn reportable(&self, session_id: &str) -> Vec<Arc<Job>> {
        if self.agent.read(Option::is_some) {
            return Vec::new();
        }
        self.entries.read(|e| {
            e.jobs
                .values()
                .filter(|j| {
                    j.owner.as_deref() == Some(session_id)
                        && j.phase.get() == Phase::Background
                        && !j.notice.is_empty()
                })
                .cloned()
                .collect()
        })
    }
    fn session_busy(&self, session_id: &str) -> bool {
        !self.agent.read(Option::is_some)
            && self.any_background(|j| j.owner.as_deref() == Some(session_id))
    }
    fn has_background(&self, session: Option<&SessionEnvironment>) -> bool {
        match session {
            Some(s) => {
                self.any_background(|j| j.owner.as_deref().is_none_or(|o| o == s.session_id()))
            }
            None => self.any_background(|_| true),
        }
    }
    async fn noticed(&self, session_id: &str) {
        let mut ended = self.ended.subscribe();
        while self.reportable(session_id).is_empty() {
            if ended.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
    fn notices(&self, session_id: &str) -> Vec<String> {
        self.reportable(session_id)
            .into_iter()
            .filter(|j| j.phase.advance(Phase::Delivered) != Phase::Delivered)
            .filter_map(|j| j.notice.take())
            .collect()
    }
    fn forget(&self, id: &str) {
        self.entries.update(|e| {
            e.jobs.remove(id);
        });
    }
    pub(super) async fn shutdown(&self) {
        let jobs = self.entries.update(|e| {
            e.closed = true;
            e.jobs.values().cloned().collect::<Vec<_>>()
        });
        for job in &jobs {
            job.abort.abort();
        }
        for job in jobs {
            job.finished.wait().await;
        }
    }
}
fn task_id() -> Result<String, String> {
    let mut bytes = [0_u8; 8];
    nanocode_platform::fill_random(&mut bytes)
        .map_err(|e| format!("Bash could not draw a background task ID: {e}"))?;
    Ok(std::iter::once('b')
        .chain(
            bytes
                .iter()
                .map(|b| char::from(TASK_ID_ALPHABET[usize::from(*b) % TASK_ID_ALPHABET.len()])),
        )
        .collect())
}
fn discard(job: &Job) {
    let (Some(path), written) = (job.output.clone(), Arc::clone(&job.written)) else {
        return;
    };
    drop(nanocode_platform::spawn_task(async move {
        written.wait().await;
        let _ = nanocode_executor::fs::remove_file(path).await;
    }));
}
#[derive(Clone)]
struct LocalBash {
    workspace: PathBuf,
    cwd: Arc<Atom<PathBuf>>,
    jobs: Arc<Jobs>,
    executor: Arc<dyn ForegroundExecutor>,
}
async fn run(
    executor: &dyn ForegroundExecutor,
    workspace: &Path,
    request: &BashRequest,
    duration: Duration,
    output: Option<&dyn OutputSink>,
) -> Outcome {
    let output = executor
        .execute(nanocode_process_contracts::ForegroundCommand {
            workspace,
            command: &request.command,
            timeout: duration,
            max_stdout: request.max_stdout_bytes,
            max_stderr: request.max_stderr_bytes,
            session: request.session.as_ref(),
            output,
        })
        .await?;
    Ok(BashResult {
        stdout: output.stdout,
        stderr: output.stderr,
        exit_code: output.exit_code,
        truncated: output.truncated,
    })
}
impl BashExecutor for LocalBash {
    fn nested_timeout_ms(&self) -> u64 {
        MAX_TIMEOUT_MS
    }
    fn has_background_jobs(&self, session: Option<&SessionEnvironment>) -> bool {
        self.jobs.has_background(session)
    }
    async fn execute(&self, request: BashRequest) -> Outcome {
        run(
            self.executor.as_ref(),
            &self.workspace,
            &request,
            Duration::from_millis(request.timeout_ms),
            None,
        )
        .await
    }
    async fn execute_with_background(
        &self,
        mut request: BashRequest,
        background: bool,
    ) -> Result<BashExecution, String> {
        let (timeout_ms, max_stderr, max_stdout) = (
            request.timeout_ms,
            request.max_stderr_bytes,
            request.max_stdout_bytes,
        );
        let timeout = Duration::from_millis(timeout_ms);
        let session = request
            .session
            .as_ref()
            .map_or("local", SessionEnvironment::session_id)
            .to_owned();
        let id = loop {
            let id = task_id()?;
            if !self.jobs.entries.read(|e| e.jobs.contains_key(&id)) {
                break id;
            }
        };
        let (capped, activity) = (Arc::new(Signal::new()), Arc::new(LastActivity::new()));
        let direct = !background
            && !request
                .call_id
                .as_ref()
                .is_some_and(|c| c.contains("/code-"));
        let marker = std::env::temp_dir().join(format!("nanocode-{session}-{id}-cwd"));
        let killed_on_timeout = direct
            && request
                .command
                .split(['&', '|', ';', '\n'])
                .next()
                .and_then(|f| f.split_whitespace().next())
                == Some("sleep");
        let given = request.directory.take();
        let tracked = direct && given.is_none();
        let directory = if let Some(given) = given {
            if direct {
                request.command = format!("eval {} < /dev/null 2>&1", quoted(&request.command));
            }
            given
        } else if direct {
            request.command = format!(
                "eval {} < /dev/null 2>&1 && pwd -P >| {}",
                quoted(&request.command),
                quoted(&marker.display().to_string())
            );
            let dir = self.cwd.get();
            if dir.is_dir() {
                dir.as_ref().clone()
            } else {
                self.cwd.set(self.workspace.clone());
                self.workspace.clone()
            }
        } else {
            self.workspace.clone()
        };
        let (output, file, written) = match output_file(&session, &id, Arc::clone(&capped)).await {
            Some((path, file, written)) => (Some(path), Some(file), written),
            None => {
                let w = Arc::new(Signal::new());
                w.fire();
                (None, None, w)
            }
        };
        let sink = TaskSink {
            file,
            activity: Arc::clone(&activity),
        };
        let oom_kills = oom_kills().await;
        let ((sender, receiver), (arm, armed), expired) = (
            watch::channel(None),
            oneshot::channel::<Duration>(),
            Arc::new(AtomicBool::new(false)),
        );
        let job = {
            let (finished, admitted, executor) = (
                Arc::new(Signal::new()),
                Arc::new(Signal::new()),
                self.executor.clone(),
            );
            let (guard, start, stopped, over) = (
                Finished(Arc::clone(&finished)),
                Arc::clone(&admitted),
                Arc::clone(&expired),
                Arc::clone(&capped),
            );
            let command = request.command.clone();
            let label = request
                .description
                .clone()
                .unwrap_or_else(|| command.clone());
            let call_id = request.call_id.clone();
            let owner = call_id
                .as_ref()
                .and_then(|id| self.jobs.owners.read(|o| o.get(id).cloned()));
            let task = nanocode_platform::spawn_task(async move {
                let _finished = guard;
                start.wait().await;
                let deadline = async move {
                    match armed.await {
                        Ok(after) => nanocode_platform::sleep(after).await,
                        Err(_) => std::future::pending().await,
                    }
                };
                let result = nanocode_sync::select! {
                    result = run(executor.as_ref(), &directory, &request, Duration::MAX, Some(&sink as &dyn OutputSink)) => result,
                    () = deadline => {
                        stopped.store(true, Ordering::SeqCst);
                        Err("Bash command stopped after reaching its background time limit".into())
                    }
                    () = over.wait() => Err("Command killed: output file exceeded 5GB".into()),
                };
                drop(sink);
                let _ = sender.send(Some(result));
            });
            let job = Arc::new(Job {
                abort: task.abort_handle(),
                finished,
                result: receiver,
                phase: AtomicPhase::new(),
                expired,
                capped,
                written,
                activity,
                id: id.clone(),
                command,
                label,
                call_id,
                owner,
                output,
                oom_kills,
                notice: Slot::default(),
            });
            self.jobs
                .entries
                .try_update(|e| {
                    (!e.closed).then(|| {
                        e.jobs.insert(id.clone(), Arc::clone(&job));
                    })
                })
                .ok_or("Bash is unavailable because the agent is shutting down")?;
            admitted.fire();
            job
        };
        struct Admission(Option<nanocode_executor::AbortHandle>);
        impl Drop for Admission {
            fn drop(&mut self) {
                if let Some(a) = self.0.take() {
                    a.abort();
                }
            }
        }
        let mut admission = Admission(Some(job.abort.clone()));
        let (timed_out, limit) = if background {
            let _ = arm.send(timeout);
            (None, timeout_ms)
        } else {
            match nanocode_platform::timeout(timeout, settled(job.result.clone())).await {
                Ok(mut result) => {
                    self.jobs.forget(&id);
                    if tracked && let Ok(result) = &mut result {
                        self.moved(&marker, result).await;
                    }
                    if let (Ok(result), Some(kills)) = (&mut result, job.memory_kills().await) {
                        let line = format!("[{kills}]\n");
                        let room = max_stderr.saturating_sub(line.len() + 1);
                        if result.stderr.len() > room {
                            result
                                .stderr
                                .truncate(result.stderr.floor_char_boundary(room));
                            result.truncated = true;
                        }
                        if !result.stderr.is_empty() && !result.stderr.ends_with('\n') {
                            result.stderr.push('\n');
                        }
                        result.stderr.push_str(&line);
                    }
                    return match result {
                        Ok(result) if result.truncated => Ok(kept(&job, result).await),
                        result => {
                            discard(&job);
                            result.map(BashExecution::Completed)
                        }
                    };
                }
                Err(_) if killed_on_timeout => {
                    self.jobs.forget(&id);
                    job.abort.abort();
                    job.finished.wait().await;
                    job.written.wait().await;
                    let output = match &job.output {
                        Some(p) => head(p, max_stdout).await,
                        None => None,
                    };
                    discard(&job);
                    let message = format!("Command timed out after {}", timed_out_after(timeout));
                    return Ok(BashExecution::Completed(BashResult {
                        stdout: output
                            .filter(|o| !o.is_empty())
                            .map_or(message.clone(), |o| format!("{message}\n{o}")),
                        stderr: String::new(),
                        exit_code: TIMED_OUT_STATUS,
                        truncated: false,
                    }));
                }
                Err(_) => {
                    let _ = arm.send(Duration::from_millis(DEFAULT_BACKGROUND_TIMEOUT_MS));
                    (Some(timeout), DEFAULT_BACKGROUND_TIMEOUT_MS)
                }
            }
        };
        admission.0 = None;
        job.phase.advance(Phase::Background);
        let output_file = job.output.clone();
        let watch = self.jobs.watch(job);
        Ok(BashExecution::Background {
            message: started(&id, output_file.as_deref(), timed_out, limit, watch),
            output_file: output_file.map(|p| p.display().to_string()),
            task_id: id,
        })
    }
}
impl LocalBash {
    async fn moved(&self, marker: &Path, result: &mut BashResult) {
        let Ok(text) = nanocode_executor::fs::read_to_string(marker).await else {
            return;
        };
        let _ = nanocode_executor::fs::remove_file(marker).await;
        let now = PathBuf::from(text.trim_end_matches('\n'));
        let root = nanocode_executor::fs::canonicalize(&self.workspace)
            .await
            .unwrap_or_else(|_| self.workspace.clone());
        if now.starts_with(&root) {
            self.cwd.set(now);
            return;
        }
        self.cwd.set(self.workspace.clone());
        if !result.stderr.is_empty() && !result.stderr.ends_with('\n') {
            result.stderr.push('\n');
        }
        result.stderr.push_str(&format!(
            "Shell cwd was reset to {}",
            self.workspace.display()
        ));
    }
}
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}
async fn kept(job: &Job, result: BashResult) -> BashExecution {
    job.written.wait().await;
    let size = match &job.output {
        Some(p) => nanocode_executor::fs::metadata(p)
            .await
            .ok()
            .map(|m| (p.display().to_string(), m.len())),
        None => None,
    };
    match size {
        Some((output_file, output_bytes)) => BashExecution::Cut {
            result,
            output_file,
            output_bytes,
        },
        None => BashExecution::Completed(result),
    }
}
async fn settled(mut receiver: watch::Receiver<Option<Outcome>>) -> Outcome {
    loop {
        if let Some(result) = receiver.borrow_and_update().clone() {
            return result;
        }
        if receiver.changed().await.is_err() {
            return Err("Bash task stopped".into());
        }
    }
}
pub(super) fn install(
    tools: ToolsBuilder,
    workspace: PathBuf,
    cwd: Arc<Atom<PathBuf>>,
    session: Option<SessionEnvironment>,
    jobs: Arc<Jobs>,
    executor: Arc<dyn ForegroundExecutor>,
) -> ToolsBuilder {
    let local = LocalBash {
        cwd,
        workspace,
        jobs,
        executor,
    };
    tools
        .tool(BashTool {
            bash: ClaudeBash::new(local.clone()),
            jobs: local.jobs.clone(),
            session,
        })
        .tool(TaskStopTool { jobs: local.jobs })
}
struct BashTool {
    bash: ClaudeBash<LocalBash>,
    jobs: Arc<Jobs>,
    session: Option<SessionEnvironment>,
}
impl Tool for BashTool {
    fn definition(&self) -> ToolDefinition {
        super::claude_output::upstream_def("Bash", false)
    }
    fn running_tasks(&self) -> Vec<RunningTask> {
        self.jobs.running(Phase::Foreground)
    }
    fn background_tasks(&self) -> Vec<RunningTask> {
        self.jobs.running(Phase::Background)
    }
    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        context: ToolContext<'life1>,
    ) -> std::pin::Pin<Box<dyn Future<Output = ToolResult> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let input = input.decode_json::<Value>()?;
            let owned = Owned {
                jobs: &self.jobs,
                call_id: context.call_id(),
            };
            self.jobs.owners.update(|o| {
                o.insert(owned.call_id.to_owned(), context.session_id().to_owned());
            });
            Ok(
                match self
                    .bash
                    .execute_call_in(
                        "Bash",
                        input,
                        crate::claude_tools::calling_session(self.session.as_ref(), context),
                        Some(context.call_id()),
                        context.directory(),
                    )
                    .await
                {
                    Ok(output) => {
                        let value = serde_json::from_str::<Value>(&output).unwrap_or(Value::Null);
                        match value["message"]
                            .as_str()
                            .filter(|_| value["background"] == true)
                        {
                            Some(msg) => ToolOutput::text(msg),
                            None => rendered(&value, !context.call_id().contains("/code-")),
                        }
                        .with_structured_result(value)
                    }
                    Err(error) => ToolOutput::error(error),
                },
            )
        })
    }
}
fn rendered(value: &Value, direct: bool) -> ToolOutput {
    let code = value["exit_code"].as_i64().unwrap_or(0);
    let text = [
        (code != 0).then(|| format!("Exit code {code}")),
        Some(without_empty_lines(value["stdout"].as_str().unwrap_or(""))),
        Some(without_empty_lines(value["stderr"].as_str().unwrap_or(""))),
        value["message"].as_str().map(str::to_owned),
    ]
    .into_iter()
    .flatten()
    .filter(|p| !p.is_empty())
    .collect::<Vec<_>>()
    .join("\n");
    match (code, text.is_empty()) {
        (0, true) => ToolOutput::text("(Bash completed with no output)"),
        (0, false) => ToolOutput::text(text),
        _ if direct => ToolOutput::error(truncated_error(text)),
        _ => ToolOutput::text(text),
    }
}
fn truncated_error(text: String) -> String {
    let units = text.encode_utf16().count();
    if units <= ERROR_CHARS + ERROR_CHARS_SLACK {
        return text;
    }
    let (mut head, mut tail) = ((0, 0), (text.len(), 0));
    for (at, c) in text.char_indices() {
        if head.1 + c.len_utf16() > ERROR_CHARS / 2 {
            break;
        }
        head = (at + c.len_utf8(), head.1 + c.len_utf16());
    }
    for (at, c) in text.char_indices().rev() {
        if tail.1 + c.len_utf16() > ERROR_CHARS - ERROR_CHARS / 2 || at < head.0 {
            break;
        }
        tail = (at, tail.1 + c.len_utf16());
    }
    format!(
        "{}\n\n... [{} characters truncated] ...\n\n{}",
        &text[..head.0],
        units - head.1 - tail.1,
        &text[tail.0..]
    )
}
fn without_empty_lines(text: &str) -> String {
    let lines: Vec<_> = text.split('\n').collect();
    let start = lines
        .iter()
        .position(|l| !l.trim().is_empty())
        .unwrap_or(lines.len());
    lines[start..].join("\n").trim_end().to_owned()
}
struct Owned<'a> {
    jobs: &'a Jobs,
    call_id: &'a str,
}
impl Drop for Owned<'_> {
    fn drop(&mut self) {
        self.jobs.owners.update(|o| {
            o.remove(self.call_id);
        });
    }
}
pub(super) struct JobNotices(pub(super) Arc<Jobs>);
impl nanocode_tool_host::CodeModeToolPolicy for JobNotices {
    fn session_notices(&self, session_id: &str) -> Vec<String> {
        self.0.notices(session_id)
    }
    fn session_busy(&self, session_id: &str) -> bool {
        self.0.session_busy(session_id)
    }
    fn session_notice<'a>(
        &'a self,
        session_id: &'a str,
    ) -> nanocode_tool_host::embedded::HostFuture<'a, ()> {
        Box::pin(self.0.noticed(session_id))
    }
    fn running_output<'a>(
        &'a self,
        call_id: &'a str,
    ) -> nanocode_tool_host::embedded::HostFuture<'a, Option<String>> {
        Box::pin(async move {
            let path = self.0.entries.read(|e| {
                e.jobs
                    .values()
                    .find(|j| j.call_id.as_deref() == Some(call_id))
                    .and_then(|j| j.output.clone())
            })?;
            tail(
                &path,
                nanocode_executor::fs::metadata(&path).await.ok()?.len(),
            )
            .await
        })
    }
}
struct TaskStopTool {
    jobs: Arc<Jobs>,
}
impl Tool for TaskStopTool {
    fn definition(&self) -> ToolDefinition {
        super::claude_output::upstream_def("TaskStop", false)
    }
    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        context: ToolContext<'life1>,
    ) -> std::pin::Pin<Box<dyn Future<Output = ToolResult> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let input = input.decode_json::<Value>()?;
            let nested = context.call_id().contains("/code-");
            Ok(match self.invoke(input, context).await {
                Ok(value) => ToolOutput::text(value.to_string()).with_structured_result(value),
                Err(error) if nested => ToolOutput::error(
                    error
                        .strip_prefix("<tool_use_error>")
                        .and_then(|e| e.strip_suffix("</tool_use_error>"))
                        .unwrap_or(&error)
                        .to_owned(),
                ),
                Err(error) => ToolOutput::error(error),
            })
        })
    }
}
impl TaskStopTool {
    async fn invoke(&self, input: Value, context: ToolContext<'_>) -> Result<Value, String> {
        let fields = input.as_object().ok_or("task input must be an object")?;
        if let Some(key) = fields
            .keys()
            .find(|k| !matches!(k.as_str(), "task_id" | "shell_id"))
        {
            return Err(format!("unsupported task option: {key}"));
        }
        let id = fields
            .get("task_id")
            .filter(|id| !id.is_null())
            .or_else(|| fields.get("shell_id"))
            .and_then(Value::as_str)
            .ok_or("<tool_use_error>Missing required parameter: task_id</tool_use_error>")?;
        let Some(job) = self.jobs.entries.read(|e| e.jobs.get(id).cloned()) else {
            return self.stop_agent(id, context).await;
        };
        let status = job.status();
        if status != "running" {
            return Err(format!("Task {id} is not running (status: {status})"));
        }
        job.abort.abort();
        job.finished.wait().await;
        Ok(json!({
            "message": format!("Successfully stopped task: {id} ({})", job.command),
            "task_id": id,
            "task_type": "local_bash",
            "command": job.command,
        }))
    }
    async fn stop_agent(&self, id: &str, context: ToolContext<'_>) -> Result<Value, String> {
        let unknown = || format!("<tool_use_error>No task found with ID: {id}</tool_use_error>");
        let (Some(sub), Some(after)) = (
            &self.jobs.subagents,
            id.parse::<u64>().ok().and_then(|a| a.checked_sub(1)),
        ) else {
            return Err(unknown());
        };
        let listed = delegate(
            &sub.list,
            json!({"include_completed": true, "after_agent_id": after, "limit": 1}),
            context,
        )
        .await?;
        let agent = listed["agents"]
            .as_array()
            .and_then(|a| a.iter().find(|a| a["agent_id"] == after + 1))
            .ok_or_else(unknown)?;
        let status = agent["status"]["state"]
            .as_str()
            .ok_or("list_agents returned an agent without a status")?;
        if !matches!(status, "pending" | "running") {
            return Err(format!("Task {id} is not running (status: {status})"));
        }
        let role = agent["role"]
            .as_str()
            .ok_or("list_agents returned an agent without a role")?;
        delegate(&sub.close, json!({"agent_id": after + 1}), context).await?;
        Ok(json!({
            "message": format!("Successfully stopped task: {id} ({role})"),
            "task_id": id,
            "task_type": "local_agent",
            "command": role,
        }))
    }
}
async fn delegate(
    tool: &Arc<dyn Tool>,
    input: Value,
    context: ToolContext<'_>,
) -> Result<Value, String> {
    let input = serde_json::value::to_raw_value(&input).map_err(|e| e.to_string())?;
    let mut output = tool
        .execute(ToolInput::Function(input), context)
        .await
        .map_err(|e| e.to_string())?;
    if !output.success {
        return Err(match output.output {
            nanocode_tool_host::contract::ToolOutputBody::Text(text) => text,
            body => body.structured_result().to_string(),
        });
    }
    Ok(output.take_structured_result())
}
