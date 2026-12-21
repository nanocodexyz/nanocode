use super::{
    CellJournaling, CellTools, ExecutionState, JournalEntry, Replaying, RuntimeEvent,
    WORKSPACE_TOOL, cell_memory, without_data_urls,
};
use serde_json::{Value, json, value::RawValue};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use zembed::{Call, Cell, Event, Limits, Output, Sandbox, SpawnOptions, Status, sandbox};

pub(super) type CallId = u32;

pub(super) struct Throw(String);
impl Throw {
    pub(super) fn type_error(message: String) -> Self {
        Self(message)
    }
}

#[cfg(target_family = "wasm")]
pub const DEFAULT_INTERRUPT_CHECKS: u64 = 10_000;
#[cfg(not(target_family = "wasm"))]
const DEFAULT_INTERRUPT_CHECKS: u64 = u64::MAX;
static CHECKS: AtomicU64 = AtomicU64::new(DEFAULT_INTERRUPT_CHECKS);
pub fn set_interrupt_checks(checks: u64) {
    CHECKS.store(checks.max(1), Ordering::Relaxed);
}

#[derive(Clone, Default)]
pub struct Interrupt(Arc<AtomicBool>);
impl Interrupt {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn raise(&self) {
        self.0.store(true, Ordering::Release);
    }
    pub fn is_raised(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

fn limits() -> Limits {
    #[cfg(target_family = "wasm")]
    zembed::WasmHost {
        wall_ms: || super::wall_ms() as f64,
        monotonic_ms: || {
            static START: std::sync::OnceLock<nanocode_platform::Instant> =
                std::sync::OnceLock::new();
            nanocode_platform::elapsed(*START.get_or_init(nanocode_platform::now)).as_secs_f64()
                * 1000.0
        },
        seed: || {
            let mut bytes = [0; 8];
            if nanocode_platform::fill_random(&mut bytes).is_ok() {
                u64::from_le_bytes(bytes)
            } else {
                super::wall_ms()
            }
        },
    }
    .install();
    Limits {
        memory_bytes: cell_memory().min(u32::MAX as usize) as u64,
        max_checks: CHECKS.load(Ordering::Relaxed),
        slice: 10000,
    }
}
pub fn embedded_snapshot_loads() -> Result<(), String> {
    Sandbox::create_lite(sandbox::Create {
        tools: vec![
            sandbox::JavaScriptOptions {
                limits: limits(),
                ..Default::default()
            }
            .into(),
        ],
        ..Default::default()
    })
    .map_err(|e| e.to_string())?
    .js
    .spawn("")
    .map(drop)
    .map_err(|e| e.to_string())
}

#[cfg(target_family = "wasm")]
fn random() -> Option<zembed::Random> {
    Some(zembed::Random {
        number: None,
        bytes: Arc::new(|buf| nanocode_platform::fill_random(buf).is_ok()),
    })
}
#[cfg(not(target_family = "wasm"))]
const fn random() -> Option<zembed::Random> {
    None
}

type Store = HashMap<String, Arc<RawValue>>;

const JOURNAL_ACTION: &str = "nanocode.journal";

#[derive(serde::Deserialize)]
struct WorkspaceResult {
    data: String,
    ok: bool,
}

#[derive(serde::Serialize)]
struct StartContext<'a> {
    tools: &'a RawValue,
    numbers: Option<Vec<f64>>,
    bytes: Vec<&'a Vec<u8>>,
    root: Option<&'a str>,
    base: f64,
    files: Vec<Option<(&'a String, bool)>>,
}

struct Machine {
    cell: Cell,
    sandbox: Sandbox,
    prefix_lines: usize,
    interrupt: Interrupt,
    phase: Phase,
    held: bool,
    results: VecDeque<(u64, String, bool)>,
    rejected: VecDeque<(CallId, String)>,
    journaled: VecDeque<CallId>,
    timers: HashMap<u64, CallId>,
}

enum Phase {
    Start,
    Paused,
    Waiting,
    Finished,
}

impl Machine {
    fn diagnostic(&self, stack: &str) -> String {
        stack
            .lines()
            .map(|line| {
                if line.starts_with("    at ")
                    && let Some((frame, location)) = line.split_once("<cell>:")
                    && let Some((number, column)) = location.split_once(':')
                    && let Ok(number) = number.parse::<usize>()
                    && number > self.prefix_lines
                {
                    return format!("{frame}<input>:{}:{column}", number - self.prefix_lines);
                }
                line.to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn resume(
        &mut self,
        state: &mut ExecutionState,
        id: u64,
        encoded: &str,
        success: bool,
    ) -> Result<Status, String> {
        let tool = state.resolve_tool(id, encoded, success)?;
        let call = tool
            .call
            .ok_or_else(|| format!("Missing promise for {id}"))?;
        let value: &RawValue = serde_json::from_str(encoded).map_err(|e| e.to_string())?;
        self.cell
            .settle_json(call, value, !success)
            .map(|s| s.status)
            .map_err(|e| e.to_string())
    }

    fn timer(&mut self, state: &mut ExecutionState, id: u64) -> Result<Status, String> {
        let call = self
            .timers
            .remove(&id)
            .ok_or_else(|| format!("Missing timer {id}"))?;
        state.fire_timeout(id);
        self.cell
            .resolve(call, Value::Null)
            .map(|s| s.status)
            .map_err(|e| e.to_string())
    }

    fn advance(&mut self, state: &mut ExecutionState) -> Result<Option<Status>, String> {
        let status = match &self.phase {
            Phase::Start => self.cell.state().status,
            Phase::Paused => self.cell.proceed().map_err(|e| e.to_string())?.status,
            Phase::Finished => return Ok(None),
            Phase::Waiting if let Some(call) = self.journaled.pop_front() => {
                self.cell
                    .resolve(call, Value::Null)
                    .map_err(|e| e.to_string())?
                    .status
            }
            Phase::Waiting if let Some((call, reason)) = self.rejected.pop_front() => {
                self.cell
                    .reject(call, reason)
                    .map_err(|e| e.to_string())?
                    .status
            }
            Phase::Waiting => match state.replaying(false) {
                Replaying::Diverged(reason) => {
                    state.send(RuntimeEvent::Diverged {
                        cell_id: state.execution_id,
                        reason,
                    });
                    self.phase = Phase::Finished;
                    return Ok(None);
                }
                Replaying::Input(JournalEntry::Result {
                    id,
                    encoded,
                    success,
                }) => self.resume(state, id, &encoded, success)?,
                Replaying::Input(JournalEntry::Timer { id }) => self.timer(state, id)?,
                Replaying::Input(entry) => return Err(format!("Unexpected input: {entry:?}")),
                Replaying::Live => {
                    if let Some((id, encoded, success)) = self.results.pop_front() {
                        self.resume(state, id, &encoded, success)?
                    } else {
                        state.send_checkpoint();
                        if !state.events.is_empty() {
                            return Ok(None);
                        }
                        let Some(id) = state.next_due_timeout(nanocode_platform::now()) else {
                            return Ok(None);
                        };
                        self.timer(state, id)?
                    }
                }
            },
        };
        Ok(Some(status))
    }

    fn report(&mut self, state: &mut ExecutionState, status: Status) -> Result<(), String> {
        if status == Status::Paused {
            self.phase = Phase::Paused;
            return Ok(());
        }
        self.outputs(state)?;
        state.flush_text();
        if status == Status::Waiting {
            self.phase = Phase::Waiting;
        } else {
            self.phase = Phase::Finished;
            if let Replaying::Diverged(reason) = state.replaying(true) {
                state.send(RuntimeEvent::Diverged {
                    cell_id: state.execution_id,
                    reason,
                });
            } else {
                let error = self
                    .cell
                    .state()
                    .error
                    .as_ref()
                    .map(|e| self.diagnostic(e.stack.as_ref().unwrap_or(&e.message)));
                state.send_terminal(error)?;
            }
        }
        Ok(())
    }

    fn outputs(&mut self, state: &mut ExecutionState) -> Result<(), String> {
        let cell_id = state.execution_id;
        for event in self.cell.drain_events() {
            match event {
                Event::Store { key, value } => {
                    let raw = serde_json::value::to_raw_value(&value).map_err(|e| e.to_string())?;
                    state.written.insert(key, Arc::from(raw));
                }
                Event::Call(Call::Tool { id, tool, .. }) if tool == JOURNAL_ACTION => {
                    state.send_checkpoint();
                    self.journaled.push_back(id);
                }
                Event::Call(Call::Tool {
                    id,
                    tool,
                    input,
                    omitted,
                    ..
                }) => {
                    let weight = if state.journaling() {
                        input.to_string().len()
                    } else {
                        0
                    };
                    let decoded = (!omitted).then_some(input);
                    match state.tool(&tool, decoded, weight, tool == "__nanocode_copy") {
                        Ok(host_id) => state.bind_tool(host_id, id),
                        Err(Throw(reason)) => self.rejected.push_back((id, reason)),
                    }
                }
                Event::Call(Call::Timer { id, delay_ms }) => {
                    self.timers
                        .insert(state.set_timeout(u64::from(delay_ms)), id);
                }
                Event::Cleared(cleared) => {
                    if let Some((&id, _)) = self.timers.iter().find(|(_, call)| **call == cleared) {
                        self.timers.remove(&id);
                        if let Some(timeout) = state.pending_timeouts.remove(&id)
                            && let Some(deadline) = timeout.deadline
                        {
                            state.timeout_order.remove(&(deadline, id));
                        }
                    }
                }
                Event::Yield => state.send(RuntimeEvent::Yielded { cell_id }),
                Event::Log(log) => state.push_text(log.text),
                Event::Notice(text) => state.send(RuntimeEvent::Notify {
                    cell_id,
                    text: without_data_urls(text),
                }),
                Event::Call(Call::Clock) => return Err("Unexpected zembed clock call".to_owned()),
                Event::Message { .. } => return Err("Unexpected zembed message".to_owned()),
                Event::Output(Output::Audio { data_url }) => {
                    let content = json!({"type":"input_audio","audio_url":data_url});
                    state.content(&content.to_string()).map_err(|e| e.0)?;
                }
                Event::Output(Output::Image { data_url, detail }) => {
                    let content =
                        json!({"type":"input_image","image_url":data_url,"detail":detail});
                    state.content(&content.to_string()).map_err(|e| e.0)?;
                }
                Event::Output(Output::Text(text)) => match text.split_at_checked(1) {
                    Some(("T", v)) => state.push_text(v.to_owned()),
                    Some(("C", v)) => state.content(v).map_err(|e| e.0)?,
                    Some(("B", v)) => {
                        let data: Vec<u8> = serde_json::from_str(v).map_err(|e| e.to_string())?;
                        let weight = data.len();
                        state.expect(JournalEntry::Bytes { data }, weight);
                    }
                    Some(("Q", v)) => {
                        state.workspace_call(serde_json::from_str(v).map_err(|e| e.to_string())?);
                    }
                    Some(("W", v)) => {
                        let result: WorkspaceResult =
                            serde_json::from_str(v).map_err(|e| e.to_string())?;
                        state.workspace_result(result.data, result.ok);
                    }
                    Some(("N", v)) => state.send(RuntimeEvent::Notify {
                        cell_id,
                        text: without_data_urls(v.to_owned()),
                    }),
                    Some((kind @ ("D" | "P" | "R"), v)) => {
                        state.value(
                            match kind {
                                "D" => 0,
                                "P" => 1,
                                _ => 2,
                            },
                            v.parse()
                                .map_err(|e: std::num::ParseFloatError| e.to_string())?,
                        );
                    }
                    _ => return Err("Invalid zembed output".to_owned()),
                },
            }
        }
        Ok(())
    }
}
/// A finished cell and its sandbox that a later host in this thread can recycle.
struct Pooled {
    sandbox: Sandbox,
    cell: Cell,
    #[cfg(any(not(target_family = "wasm"), feature = "local-cells-builtins"))]
    transfers: Arc<nanocode_sync::Slot<crate::engine::bytes::Transfers>>,
}

thread_local! {
    static POOL: std::cell::RefCell<Vec<Pooled>> = const { std::cell::RefCell::new(Vec::new()) };
}

const POOL_SIZE: usize = 2;

pub struct EmbeddedHost {
    spare: Option<(Sandbox, Cell)>,
    state: ExecutionState,
    machine: Option<Machine>,
    #[cfg(any(not(target_family = "wasm"), feature = "local-cells-builtins"))]
    workspace: Option<(String, Arc<dyn sandbox::files::backend::Backend>)>,
    #[cfg(any(not(target_family = "wasm"), feature = "local-cells-builtins"))]
    transfers: Arc<nanocode_sync::Slot<crate::engine::bytes::Transfers>>,
    #[cfg(any(not(target_family = "wasm"), feature = "local-cells-builtins"))]
    byte_handles: Vec<u64>,
}

impl Drop for EmbeddedHost {
    fn drop(&mut self) {
        if self.workspace_root().is_some() {
            return;
        }
        let Some((sandbox, cell)) = self.spare.take() else {
            return;
        };
        let pooled = Pooled {
            sandbox,
            cell,
            #[cfg(any(not(target_family = "wasm"), feature = "local-cells-builtins"))]
            transfers: self.transfers.clone(),
        };
        POOL.with(|pool| {
            let mut pool = pool.borrow_mut();
            if pool.len() < POOL_SIZE {
                pool.push(pooled);
            }
        });
    }
}

impl EmbeddedHost {
    pub fn spawn() -> Result<Self, String> {
        Ok(Self {
            state: ExecutionState::new(),
            spare: None,
            machine: None,
            #[cfg(any(not(target_family = "wasm"), feature = "local-cells-builtins"))]
            workspace: None,
            #[cfg(any(not(target_family = "wasm"), feature = "local-cells-builtins"))]
            transfers: Arc::new(nanocode_sync::Slot::new(None)),
            #[cfg(any(not(target_family = "wasm"), feature = "local-cells-builtins"))]
            byte_handles: Vec::new(),
        })
    }
    #[cfg(any(not(target_family = "wasm"), feature = "local-cells-builtins"))]
    pub fn grant_bytes(&mut self, id: u64) {
        self.byte_handles.push(id);
    }
    #[cfg(any(not(target_family = "wasm"), feature = "local-cells-builtins"))]
    pub fn with_workspace(
        mut self,
        root: String,
        backend: Arc<dyn sandbox::files::backend::Backend>,
    ) -> Self {
        self.workspace = Some((root, backend));
        self
    }
    fn workspace_root(&self) -> Option<&str> {
        #[cfg(any(not(target_family = "wasm"), feature = "local-cells-builtins"))]
        return self.workspace.as_ref().map(|(root, _)| root.as_str());
        #[cfg(not(any(not(target_family = "wasm"), feature = "local-cells-builtins")))]
        None
    }
    pub async fn spawn_available() -> Result<Self, String> {
        Self::spawn()
    }

    fn tools(&self) -> Vec<sandbox::Tool> {
        #[cfg_attr(
            all(target_family = "wasm", not(feature = "local-cells-builtins")),
            expect(unused_mut, reason = "only builtin cells add the byte and file tools")
        )]
        let mut tools = vec![sandbox::JavaScriptOptions::default().into()];
        #[cfg(any(not(target_family = "wasm"), feature = "local-cells-builtins"))]
        {
            let transfers = self.transfers.clone();
            tools.push(
                sandbox::tool("nanocode").sync_action("bytes", move |input: String| {
                    let failed = || zembed::ActionError::from("Byte transfer refused");
                    let mut state = transfers.take().ok_or_else(failed)?;
                    let reply = state.request(&input);
                    transfers.put(state);
                    reply.map(Value::String).ok_or_else(failed)
                }),
            );
            if let Some((root, backend)) = &self.workspace {
                tools.push(
                    sandbox::FsOptions {
                        backend: Some(backend.clone()),
                        root: Some(root.clone()),
                        ..Default::default()
                    }
                    .into(),
                );
            }
        }
        tools
    }

    pub fn start_cell(
        &mut self,
        execution_id: u64,
        source: &str,
        stored: Store,
        tools: Arc<CellTools>,
        prelude: Option<Arc<str>>,
        journaling: Option<CellJournaling>,
        interrupt: Interrupt,
    ) -> Result<(), String> {
        self.machine = None;
        self.state.events.clear();
        if self.spare.is_none() && self.workspace_root().is_none()
            && let Some(pooled) = POOL.with(|pool| pool.borrow_mut().pop())
        {
            #[cfg(any(not(target_family = "wasm"), feature = "local-cells-builtins"))]
            {
                self.transfers = pooled.transfers;
            }
            self.spare = Some((pooled.sandbox, pooled.cell));
        }
        #[cfg(any(not(target_family = "wasm"), feature = "local-cells-builtins"))]
        self.transfers
            .put(crate::engine::bytes::Transfers::new(std::mem::take(
                &mut self.byte_handles,
            )));
        self.state
            .begin(execution_id, stored, tools.clone(), journaling);
        let stored = self
            .state
            .stored
            .iter()
            .map(|(k, v)| serde_json::from_str(v.get()).map(|value| (k.clone(), value)))
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())?;
        let mut numbers = Vec::new();
        let mut bytes = Vec::new();
        let mut calls = Vec::new();
        let mut files = Vec::new();
        for entry in self.state.replay.iter().flat_map(|r| &r.entries) {
            match entry {
                JournalEntry::Call {
                    id,
                    name,
                    host: true,
                    ..
                } if name == WORKSPACE_TOOL => {
                    calls.push((*id, files.len()));
                    files.push(None);
                }
                JournalEntry::Result {
                    id,
                    encoded,
                    success,
                } if let Some(&(_, at)) = calls.iter().find(|(call, _)| call == id)
                    && let Some(file) = files.get_mut(at) =>
                {
                    *file = Some((encoded, *success));
                }
                JournalEntry::Clock { value }
                | JournalEntry::Random { value }
                | JournalEntry::Monotonic { value } => numbers.push(*value),
                JournalEntry::Bytes { data } => bytes.push(data),
                _ => (),
            }
        }
        let replay = self.state.journaling().then_some(numbers);
        #[cfg(any(not(target_family = "wasm"), feature = "local-cells-builtins"))]
        let root = self.workspace.as_ref().map(|(root, _)| root.as_str());
        #[cfg(not(any(not(target_family = "wasm"), feature = "local-cells-builtins")))]
        let root = None::<&str>;
        let context = serde_json::value::to_raw_value(&StartContext {
            tools: &tools.all_tools,
            numbers: replay,
            bytes,
            root,
            base: self.state.monotonic_base,
            files,
        })
        .map_err(|e| e.to_string())?;
        let mut script = String::new();
        if tools.image_reader {
            script.push_str("const __images = ");
        }
        script.push_str("globalThis.__nanocodeStart(");
        if let Some(prelude) = prelude {
            script.push_str("function(tools, call, callSync){\n");
            script.push_str(&prelude);
            script.push_str("\n}");
        }
        script.push_str(");\n");
        script.push_str("await (async () => {\n");
        let prefix_lines = script.lines().count();
        script.push_str(source);
        script.push_str("\n})();");
        if tools.image_reader {
            script.push_str(" const __pending = __images(); if (__pending) await __pending;");
        }
        let limits = limits();
        let (sandbox, previous) = match self.spare.take() {
            Some((sandbox, cell)) if root.is_none() => (sandbox, Some(cell)),
            _ => (
                Sandbox::create_lite(sandbox::Create {
                    tools: self.tools(),
                    random: random(),
                    limits: sandbox::Limits {
                        fuel: Some(10_000_000_000),
                        ..Default::default()
                    },
                    ..Default::default()
                })
                .map_err(|e| e.to_string())?,
                None,
            ),
        };
        self.machine = Some(Machine {
            prefix_lines,
            cell: sandbox
                .js
                .spawn_reusing(
                    &script,
                    SpawnOptions {
                        limits,
                        all_tools: Some(&context),
                        stored,
                        storage_bytes: cell_memory()
                            .try_into()
                            .map_err(|e: std::num::TryFromIntError| e.to_string())?,
                        ..Default::default()
                    },
                    previous,
                )
                .map_err(|e| e.to_string())?,
            sandbox,
            interrupt,
            phase: Phase::Start,
            held: false,
            results: VecDeque::new(),
            rejected: VecDeque::new(),
            journaled: VecDeque::new(),
            timers: HashMap::new(),
        });
        Ok(())
    }

    pub async fn read_event(&mut self) -> Result<RuntimeEvent, String> {
        loop {
            if let Some(event) = self.state.events.pop_front() {
                return Ok(event);
            }
            let Some(machine) = self.machine.as_mut() else {
                return std::future::pending().await;
            };
            if machine.interrupt.is_raised() {
                self.terminate().await;
                continue;
            }
            if machine.held {
                return std::future::pending().await;
            }
            if let Some(status) = machine.advance(&mut self.state)? {
                if let Err(message) = machine.report(&mut self.state, status) {
                    self.state.send_terminal(Some(message))?;
                    machine.phase = Phase::Finished;
                }
                #[cfg(not(target_family = "wasm"))]
                if matches!(machine.phase, Phase::Paused) {
                    nanocode_executor::yield_now().await;
                }
            } else if self.state.events.is_empty() && !matches!(machine.phase, Phase::Finished) {
                let Some(delay) = self.state.next_timeout_wait() else {
                    return std::future::pending().await;
                };
                nanocode_platform::sleep(delay).await;
            }
            if matches!(machine.phase, Phase::Finished) {
                self.spare = self
                    .machine
                    .take()
                    .map(|machine| (machine.sandbox, machine.cell));
                self.state.clear();
            }
        }
    }

    pub fn send_tool_result(
        &mut self,
        execution_id: u64,
        id: u64,
        encoded: String,
        success: bool,
    ) -> Result<(), String> {
        if self.state.execution_id == execution_id
            && let Some(machine) = &mut self.machine
        {
            machine.results.push_back((id, encoded, success));
        }
        Ok(())
    }
    pub fn send_tool_result_value(
        &mut self,
        execution_id: u64,
        id: u64,
        value: Value,
        success: bool,
    ) -> Result<(), String> {
        self.send_tool_result(execution_id, id, value.to_string(), success)
    }
    pub fn hold(&mut self, execution_id: u64) -> Result<(), String> {
        if self.state.execution_id == execution_id
            && let Some(machine) = &mut self.machine
            && !machine.held
        {
            machine.held = true;
            self.state.send(RuntimeEvent::Held {
                cell_id: execution_id,
            });
        }
        Ok(())
    }
    pub const fn release(&mut self, execution_id: u64) -> Result<(), String> {
        if self.state.execution_id == execution_id
            && let Some(machine) = &mut self.machine
        {
            machine.held = false;
        }
        Ok(())
    }
    pub async fn terminate(&mut self) {
        self.spare = None;
        self.machine = None;
        self.state.clear();
    }
    pub fn take_stored(&mut self) -> Store {
        self.state.take_written()
    }
}
