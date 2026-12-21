pub(crate) mod host;
pub use host::embedded_snapshot_loads;
use host::{CallId, Throw};
use std::{
    collections::{BTreeSet, HashMap, VecDeque},
    sync::{
        Arc, LazyLock, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use nanocode_platform::Instant;
use serde_json::{Value, value::RawValue};

use nanocode_tool_contracts::ToolOutputContent;

use nanocode_cell_journal::{CellJournaling, JournalEntry, JournalWriter};

pub enum RuntimeEvent {
    ToolCall {
        cell_id: u64,
        id: u64,
        name: String,
        input: Value,
        host: bool,
    },
    Notify {
        cell_id: u64,
        text: String,
    },
    Content {
        cell_id: u64,
        content: ToolOutputContent,
    },
    Yielded {
        cell_id: u64,
    },
    Done {
        cell_id: u64,
        stored: HashMap<String, Arc<RawValue>>,
    },
    Error {
        cell_id: u64,
        message: String,
        stored: HashMap<String, Arc<RawValue>>,
    },
    Held {
        cell_id: u64,
    },
    Waiting {
        cell_id: u64,
    },
    Replayed {
        cell_id: u64,
    },
    Diverged {
        cell_id: u64,
        reason: String,
    },
}

impl RuntimeEvent {
    pub const fn cell_id(&self) -> u64 {
        match self {
            Self::ToolCall { cell_id, .. }
            | Self::Notify { cell_id, .. }
            | Self::Content { cell_id, .. }
            | Self::Yielded { cell_id, .. }
            | Self::Done { cell_id, .. }
            | Self::Error { cell_id, .. }
            | Self::Held { cell_id }
            | Self::Waiting { cell_id }
            | Self::Replayed { cell_id }
            | Self::Diverged { cell_id, .. } => *cell_id,
        }
    }
}

static CELL_MEMORY: LazyLock<AtomicUsize> =
    LazyLock::new(|| AtomicUsize::new(crate::engine::memory::machine_cell_memory()));

pub fn set_cell_memory(bytes: usize) {
    CELL_MEMORY.store(bytes, Ordering::Relaxed);
}

pub fn cell_memory() -> usize {
    CELL_MEMORY.load(Ordering::Relaxed)
}

pub(crate) struct PendingTool {
    pub(crate) call: Option<CallId>,
}

pub(crate) struct ExecutionState {
    pub(crate) execution_id: u64,
    pub(crate) events: VecDeque<RuntimeEvent>,
    stored: HashMap<String, Arc<RawValue>>,
    written: HashMap<String, Arc<RawValue>>,
    tools: Option<Arc<CellTools>>,
    pending_tools: HashMap<u64, PendingTool>,
    settles: HashMap<u64, (CallId, bool)>,
    pending_timeouts: HashMap<u64, PendingTimeout>,
    timeout_order: BTreeSet<(Instant, u64)>,
    next_tool_id: u64,
    next_timeout_id: u64,
    pending_text: Option<String>,
    journal: Option<JournalWriter>,
    replay: Option<Replay>,
    settling: Option<Option<String>>,
    exited: Option<Option<String>>,
    started: Instant,
    monotonic_base: f64,
    workspace_call: Option<u64>,
}

struct Replay {
    entries: Vec<JournalEntry>,
    pos: usize,
    diverged: Option<String>,
}

enum Expectation {
    Live(JournalEntry),
    Replayed(JournalEntry),
    Diverged,
}

pub(crate) enum Replaying {
    Live,
    Input(JournalEntry),
    Diverged(String),
}

const PENDING_TEXT_BYTES: usize = 64 * 1024;
const WORKSPACE_TOOL: &str = "ws";

impl ExecutionState {
    pub(crate) fn new() -> Self {
        Self {
            execution_id: 0,
            events: VecDeque::new(),
            stored: HashMap::new(),
            written: HashMap::new(),
            tools: None,
            pending_tools: HashMap::new(),
            settles: HashMap::new(),
            pending_timeouts: HashMap::new(),
            timeout_order: BTreeSet::new(),
            next_tool_id: 1,
            next_timeout_id: 1,
            pending_text: None,
            journal: None,
            replay: None,
            settling: None,
            exited: None,
            started: nanocode_platform::now(),
            monotonic_base: 0.0,
            workspace_call: None,
        }
    }

    pub(crate) fn begin(
        &mut self,
        execution_id: u64,
        stored: HashMap<String, Arc<RawValue>>,
        tools: Arc<CellTools>,
        journaling: Option<CellJournaling>,
    ) {
        let (journal, replay, monotonic_base) =
            journaling.map_or((None, None, 0.0), |journaling| {
                let monotonic_base = journaling
                    .started_at_ms
                    .filter(|_| journaling.replay.is_some())
                    .map_or(0.0, |started_at_ms| {
                        wall_since(started_at_ms).as_secs_f64() * 1000.0
                    });
                (
                    Some(journaling.journal.writer()),
                    journaling.replay.map(|entries| Replay {
                        entries,
                        pos: 0,
                        diverged: None,
                    }),
                    monotonic_base,
                )
            });
        self.execution_id = execution_id;
        self.stored = stored;
        self.written.clear();
        self.tools = Some(tools);
        self.pending_tools.clear();
        self.settles.clear();
        self.pending_timeouts.clear();
        self.timeout_order.clear();
        self.next_tool_id = 1;
        self.next_timeout_id = 1;
        self.pending_text = None;
        self.journal = journal;
        self.replay = replay;
        self.settling = None;
        self.exited = None;
        self.started = nanocode_platform::now();
        self.monotonic_base = monotonic_base;
        self.workspace_call = None;
    }

    pub(crate) fn clear(&mut self) {
        self.tools = None;
        self.pending_tools.clear();
        self.settles.clear();
        self.pending_timeouts.clear();
        self.timeout_order.clear();
        self.journal = None;
        self.replay = None;
    }

    pub(crate) const fn journaling(&self) -> bool {
        self.journal.is_some() || self.replay.is_some()
    }

    fn record(&mut self, entry: JournalEntry, weight: usize) {
        if let Some(journal) = &mut self.journal {
            journal.record(entry, weight);
        }
    }

    fn expect(&mut self, wanted: JournalEntry, weight: usize) -> Expectation {
        if self
            .replay
            .as_ref()
            .is_some_and(|replay| replay.diverged.is_none() && replay.pos >= replay.entries.len())
        {
            self.finish_replay();
        }
        let Some(replay) = self.replay.as_mut() else {
            if self.journal.is_some() {
                self.record(wanted.clone(), weight);
            }
            return Expectation::Live(wanted);
        };
        if replay.diverged.is_some() {
            return Expectation::Diverged;
        }
        match replay.entries.get(replay.pos).cloned() {
            Some(found) if found.same_step(&wanted) => {
                replay.pos += 1;
                self.record(found.clone(), weight);
                Expectation::Replayed(found)
            }
            found => {
                replay.diverged = Some(divergence(replay.pos, found.as_ref(), &wanted));
                Expectation::Diverged
            }
        }
    }

    fn finish_replay(&mut self) {
        if self.replay.take().is_none() {
            return;
        }
        let now = nanocode_platform::now();
        let mut scheduled = Vec::new();
        for (id, timeout) in &mut self.pending_timeouts {
            let Some((at_ms, delay_ms)) = timeout.planned.take() else {
                continue;
            };
            let due =
                Duration::from_millis(delay_ms.saturating_add(1)).saturating_sub(wall_since(at_ms));
            timeout.deadline = now.checked_add(due);
            if let Some(deadline) = timeout.deadline {
                scheduled.push((deadline, *id));
            }
        }
        self.timeout_order.extend(scheduled);
        self.send(RuntimeEvent::Replayed {
            cell_id: self.execution_id,
        });
    }

    pub(crate) fn replaying(&mut self, finished: bool) -> Replaying {
        let Some(replay) = self.replay.as_ref() else {
            return Replaying::Live;
        };
        if let Some(reason) = &replay.diverged {
            return Replaying::Diverged(reason.clone());
        }
        let position = replay.pos;
        let Some(entry) = replay.entries.get(position).cloned() else {
            self.finish_replay();
            return Replaying::Live;
        };
        if finished {
            return Replaying::Diverged(format!(
                "the script finished before journal entry {position} ({})",
                entry.describe()
            ));
        }
        let known = match &entry {
            JournalEntry::Result { id, .. } => self.pending_tools.contains_key(id),
            JournalEntry::Timer { id } => self.pending_timeouts.contains_key(id),
            _ => false,
        };
        if !known {
            return Replaying::Diverged(format!(
                "the script did not reach {} that the journal recorded at entry {position}",
                entry.describe()
            ));
        }
        if let Some(replay) = self.replay.as_mut() {
            replay.pos += 1;
        }
        Replaying::Input(entry)
    }

    pub(crate) fn send(&mut self, event: RuntimeEvent) {
        self.flush_text();
        if let Some(journal) = &mut self.journal {
            journal.publish();
        }
        self.events.push_back(event);
    }

    pub(crate) fn flush_text(&mut self) {
        let Some(text) = self.pending_text.take() else {
            return;
        };
        self.events.push_back(RuntimeEvent::Content {
            cell_id: self.execution_id,
            content: ToolOutputContent::InputText { text },
        });
    }

    fn push_text(&mut self, text: String) {
        let text = without_data_urls(text);
        match self.pending_text.as_mut() {
            Some(buffered) => {
                buffered.push('\n');
                buffered.push_str(&text);
            }
            None => self.pending_text = Some(text),
        }
        if self
            .pending_text
            .as_ref()
            .is_some_and(|buffered| buffered.len() >= PENDING_TEXT_BYTES)
        {
            self.flush_text();
        }
    }

    fn tool(
        &mut self,
        name: &str,
        decoded: Option<Value>,
        weight_hint: usize,
        host: bool,
    ) -> Result<u64, Throw> {
        let (name, input) = if !host && let Some(tools) = self.tools.as_ref() {
            if let Some(meta) = tools.by_name.get(name) {
                let input = match decoded {
                    Some(v) => v,
                    None if meta.is_function => Value::Object(serde_json::Map::new()),
                    None => Value::Null,
                };
                if let Some(schema) = meta.schema(&tools.tools)
                    && let Err(reason) = schema.validate_root(&input)
                {
                    return Err(Throw::type_error(format!(
                        "Invalid arguments for tool {name}: {reason}"
                    )));
                }
                (meta.tool_name.clone(), input)
            } else if let Some((prefix, method)) = split_mcp_deferred(name)
                && let Some(caller) = tools.mcp_callers.get(prefix)
            {
                let args = match decoded {
                    Some(v) if !v.is_null() => v,
                    _ => Value::Object(serde_json::Map::new()),
                };
                let mut map = serde_json::Map::with_capacity(2);
                map.insert("name".to_owned(), Value::String(method.to_owned()));
                map.insert("arguments".to_owned(), args);
                (caller.clone(), Value::Object(map))
            } else {
                (name.to_owned(), decoded.unwrap_or(Value::Null))
            }
        } else {
            (name.to_owned(), decoded.unwrap_or(Value::Null))
        };
        let id = self.next_tool_id;
        self.next_tool_id = self.next_tool_id.saturating_add(1);
        self.pending_tools.insert(id, PendingTool { call: None });
        let cell_id = self.execution_id;
        if !self.journaling() {
            self.send(RuntimeEvent::ToolCall {
                cell_id,
                id,
                name,
                input,
                host,
            });
            return Ok(id);
        }
        let weight = name.len().saturating_add(weight_hint);
        match self.expect(
            JournalEntry::Call {
                id,
                name,
                input,
                host,
            },
            weight,
        ) {
            Expectation::Live(JournalEntry::Call {
                id,
                name,
                input,
                host,
            }) => self.send(RuntimeEvent::ToolCall {
                cell_id,
                id,
                name,
                input,
                host,
            }),
            Expectation::Live(_) | Expectation::Replayed(_) => self.flush_text(),
            Expectation::Diverged => {}
        }
        Ok(id)
    }

    fn content(&mut self, content_json: &str) -> Result<(), Throw> {
        let content: ToolOutputContent = serde_json::from_str(content_json)
            .map_err(|error| Throw::type_error(format!("invalid output content: {error}")))?;
        let content = match content {
            ToolOutputContent::InputAudio { ref audio_url }
                if crate::engine::audio::wav_duration_seconds(audio_url)
                    .is_some_and(|duration| duration < 0.025) =>
            {
                ToolOutputContent::InputText {
                    text: "Audio output omitted because the clip is shorter than 25 ms; use a longer clip.".to_owned(),
                }
            }
            content => content,
        };
        match content {
            ToolOutputContent::InputText { text } => self.push_text(text),
            content => self.send(RuntimeEvent::Content {
                cell_id: self.execution_id,
                content,
            }),
        }
        Ok(())
    }

    fn set_timeout(&mut self, delay_ms: u64) -> u64 {
        let id = self.next_timeout_id;
        self.next_timeout_id = self.next_timeout_id.saturating_add(1);
        let mut deadline = nanocode_platform::now().checked_add(Duration::from_millis(delay_ms));
        let mut planned = None;
        if self.journaling() {
            let wanted = JournalEntry::Timeout {
                id,
                delay_ms,
                at_ms: wall_ms(),
            };
            match self.expect(wanted, 0) {
                Expectation::Replayed(JournalEntry::Timeout { at_ms, .. }) => {
                    planned = Some((at_ms, delay_ms));
                    deadline = None;
                }
                Expectation::Diverged => deadline = None,
                Expectation::Live(_) | Expectation::Replayed(_) => {}
            }
        }
        if let Some(deadline) = deadline {
            self.timeout_order.insert((deadline, id));
        }
        self.pending_timeouts
            .insert(id, PendingTimeout { deadline, planned });
        id
    }

    fn value(&mut self, kind: u8, value: f64) {
        if !self.journaling() {
            return;
        }
        let wanted = match kind {
            0 => JournalEntry::Clock { value },
            1 => JournalEntry::Monotonic { value },
            _ => JournalEntry::Random { value },
        };
        self.expect(wanted, 0);
    }

    fn workspace_call(&mut self, input: Value) {
        if !self.journaling() {
            return;
        }
        let id = self.next_tool_id;
        self.next_tool_id = self.next_tool_id.saturating_add(1);
        let weight = WORKSPACE_TOOL.len().saturating_add(input.to_string().len());
        let name = WORKSPACE_TOOL.to_owned();
        let call = JournalEntry::Call {
            id,
            name,
            input,
            host: true,
        };
        if !matches!(self.expect(call, weight), Expectation::Diverged) {
            self.workspace_call = Some(id);
        }
    }

    fn workspace_result(&mut self, encoded: String, success: bool) {
        let Some(id) = self.workspace_call.take() else {
            return;
        };
        let weight = encoded.len();
        self.expect(
            JournalEntry::Result {
                id,
                encoded,
                success,
            },
            weight,
        );
    }

    pub(crate) fn bind_tool(&mut self, id: u64, call: CallId) {
        if let Some(tool) = self.pending_tools.get_mut(&id) {
            tool.call = Some(call);
        }
    }

    pub(crate) fn resolve_tool(
        &mut self,
        id: u64,
        encoded: &str,
        success: bool,
    ) -> Result<PendingTool, String> {
        let Some(tool) = self.pending_tools.remove(&id) else {
            return Err(format!(
                "embedded Code Mode received a result for unknown tool call {id}"
            ));
        };
        if self.journal.is_some() {
            self.record(
                JournalEntry::Result {
                    id,
                    encoded: encoded.to_owned(),
                    success,
                },
                encoded.len(),
            );
        }
        Ok(tool)
    }

    pub(crate) fn fire_timeout(&mut self, id: u64) -> bool {
        let Some(timeout) = self.pending_timeouts.remove(&id) else {
            return false;
        };
        if let Some(deadline) = timeout.deadline {
            self.timeout_order.remove(&(deadline, id));
        }
        self.record(JournalEntry::Timer { id }, 0);
        true
    }

    pub(crate) fn next_timeout_wait(&self) -> Option<Duration> {
        let now = nanocode_platform::now();
        self.timeout_order
            .first()
            .map(|(deadline, _)| deadline.saturating_duration_since(now))
    }

    pub(crate) fn next_due_timeout(&self, at: Instant) -> Option<u64> {
        self.timeout_order
            .first()
            .filter(|(deadline, _)| *deadline <= at)
            .map(|(_, id)| *id)
    }

    pub(crate) fn send_terminal(&mut self, error: Option<String>) -> Result<(), String> {
        let cell_id = self.execution_id;
        let stored = self.take_written();
        let event = match error {
            None => RuntimeEvent::Done { cell_id, stored },
            Some(message) => RuntimeEvent::Error {
                cell_id,
                message,
                stored,
            },
        };
        self.send(event);
        Ok(())
    }

    pub(crate) fn take_written(&mut self) -> HashMap<String, Arc<RawValue>> {
        std::mem::take(&mut self.written)
    }

    pub(crate) fn send_checkpoint(&mut self) {
        if self.replay.is_none()
            && self
                .journal
                .as_ref()
                .is_some_and(JournalWriter::unpublished)
        {
            self.send(RuntimeEvent::Waiting {
                cell_id: self.execution_id,
            });
        }
    }
}

struct PendingTimeout {
    deadline: Option<Instant>,
    planned: Option<(u64, u64)>,
}

const DATA_SCHEME: &str = "data:";
const BASE64_MARK: &str = ";base64,";
const MEDIA_NAME_BYTES: usize = 127;

fn media_type(text: &str) -> bool {
    let name = |part: &str| {
        !part.is_empty()
            && part.len() <= MEDIA_NAME_BYTES
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-'))
    };
    text.split_once('/')
        .is_some_and(|(kind, subtype)| name(kind) && name(subtype))
}

fn without_data_urls(text: String) -> String {
    let mut out = String::new();
    let mut from = 0;
    let mut search = 0;
    while let Some(found) = text[search..].find(DATA_SCHEME) {
        let media = search + found + DATA_SCHEME.len();
        let window_end = text.floor_char_boundary(
            (media + MEDIA_NAME_BYTES + 1 + MEDIA_NAME_BYTES + BASE64_MARK.len()).min(text.len()),
        );
        let window = &text[media..window_end];
        let Some(mark) = window
            .find(BASE64_MARK)
            .filter(|mark| media_type(&window[..*mark]))
        else {
            search = media;
            continue;
        };
        let kind = window[..mark].to_ascii_lowercase();
        let start = media + mark + BASE64_MARK.len();
        let length = text.as_bytes()[start..]
            .iter()
            .take_while(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=' | b'-' | b'_')
            })
            .count();
        let advice = if kind.starts_with("image/") {
            "pass the value to image() to see it"
        } else if kind.starts_with("audio/") {
            "pass the value to audio() to hear it"
        } else {
            "write it to a file to use it"
        };
        let note = format!("[{length} base64 characters not printed as text; {advice}]");
        if length > note.len() {
            out.push_str(&text[from..start]);
            out.push_str(&note);
            from = start + length;
        }
        search = start + length;
    }
    if from == 0 {
        return text;
    }
    out.push_str(&text[from..]);
    out
}

fn wall_since(at_ms: u64) -> Duration {
    nanocode_platform::UNIX_EPOCH
        .checked_add(Duration::from_millis(at_ms))
        .and_then(|at| nanocode_platform::system_time().duration_since(at).ok())
        .unwrap_or_default()
}

fn wall_ms() -> u64 {
    nanocode_platform::system_time()
        .duration_since(nanocode_platform::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

fn divergence(position: usize, found: Option<&JournalEntry>, wanted: &JournalEntry) -> String {
    match found {
        Some(found) => format!(
            "at journal entry {position} the script reached {} where the journal recorded {}",
            wanted.describe(),
            found.describe()
        ),
        None => format!(
            "the script reached {} past the journal's end",
            wanted.describe()
        ),
    }
}

struct ToolMeta {
    tool_name: String,
    is_function: bool,
    raw_index: usize,
    input_schema: OnceLock<Option<Box<crate::engine::schema::CompiledSchema>>>,
}

impl ToolMeta {
    #[inline]
    fn schema(&self, tools: &[Arc<Value>]) -> Option<&crate::engine::schema::CompiledSchema> {
        if !self.is_function {
            return None;
        }
        self.input_schema
            .get_or_init(|| {
                tools
                    .get(self.raw_index)
                    .and_then(|tool| tool.get("input_schema"))
                    .and_then(crate::engine::schema::CompiledSchema::compile)
                    .map(Box::new)
            })
            .as_deref()
    }
}

fn split_mcp_deferred(name: &str) -> Option<(&str, &str)> {
    let rest = name.strip_prefix("mcp__")?;
    let sep = rest.find("__")?;
    if sep == 0 {
        return None;
    }
    let split = 5 + sep + 2;
    (split < name.len()).then_some((&name[..split], &name[split..]))
}

pub struct CellTools {
    all_tools: Box<RawValue>,
    image_reader: bool,
    tools: Arc<[Arc<Value>]>,
    by_name: HashMap<String, ToolMeta>,
    mcp_callers: HashMap<String, String>,
}

impl CellTools {
    pub fn encode(tools: &[Value]) -> Result<Self, String> {
        Self::shared(tools.iter().cloned().map(Arc::new).collect())
    }

    pub fn shared(tools: Arc<[Arc<Value>]>) -> Result<Self, String> {
        let mut by_name = HashMap::with_capacity(tools.len());
        let mut mcp_callers = HashMap::new();
        for (raw_index, tool) in tools.iter().enumerate() {
            let Some(name) = tool.get("name").and_then(Value::as_str) else {
                continue;
            };
            let tool_name = tool
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or(name)
                .to_owned();
            let is_function = tool.get("kind").and_then(Value::as_str) == Some("function");
            if let Some(prefix) = name.strip_suffix("call_tool")
                && prefix.starts_with("mcp__")
                && prefix.ends_with("__")
                && prefix.len() > 7
            {
                mcp_callers.insert(prefix.to_owned(), tool_name.clone());
            }
            by_name.insert(
                name.to_owned(),
                ToolMeta {
                    tool_name,
                    is_function,
                    raw_index,
                    input_schema: OnceLock::new(),
                },
            );
        }
        Ok(Self {
            all_tools: serde_json::value::to_raw_value(&tools).map_err(|e| e.to_string())?,
            image_reader: tools.iter().any(|tool| tool.get("image_reader").is_some()),
            tools,
            by_name,
            mcp_callers,
        })
    }
}
