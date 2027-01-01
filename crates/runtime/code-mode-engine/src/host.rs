use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use djs_embed::{CallId, Instance, Interrupt, Parked, Step, Value};
use nanocode_platform::Instant;
use serde_json::value::RawValue;

use crate::{
    CellJournaling, JournalEntry,
    cell::{
        BOOTSTRAP_MODULE, CellTools, ExecutionState, NEXT, Prepared, RUN_CELL, Replaying, Reply,
        RuntimeEvent, Unprepared, prepared,
    },
};

#[cfg(target_family = "wasm")]
pub const DEFAULT_INTERRUPT_CHECKS: u64 = 10_000;

const OUT_OF_MEMORY: &str = "Script stopped: the cell ran out of memory.";
const EXHAUSTED: &str = "Script stopped: one synchronous run exceeded this host's CPU budget for a cell. Split long loops with await (for example await new Promise((resolve) => setTimeout(resolve, 0))).";
const PARK_AFTER: Duration = Duration::from_millis(1);

#[cfg(target_family = "wasm")]
static INTERRUPT_CHECKS: AtomicU64 = AtomicU64::new(DEFAULT_INTERRUPT_CHECKS);
#[cfg(not(target_family = "wasm"))]
static INTERRUPT_CHECKS: AtomicU64 = AtomicU64::new(u64::MAX);
static TYPECHECK: AtomicBool = AtomicBool::new(false);

pub fn set_typecheck(enabled: bool) {
    TYPECHECK.store(enabled, Ordering::Relaxed);
}

pub fn typecheck_enabled() -> bool {
    TYPECHECK.load(Ordering::Relaxed)
}

pub fn set_interrupt_checks(checks: u64) {
    INTERRUPT_CHECKS.store(checks.max(1), Ordering::Relaxed);
}

fn random_seed() -> Result<u64, String> {
    static SEED_STATE: OnceLock<AtomicU64> = OnceLock::new();
    let counter = match SEED_STATE.get() {
        Some(c) => c,
        None => {
            let mut seed = [0; size_of::<u64>()];
            nanocode_platform::fill_random(&mut seed)
                .map_err(|e| format!("embedded Code Mode has no randomness: {e}"))?;
            SEED_STATE.get_or_init(|| AtomicU64::new(u64::from_le_bytes(seed)))
        }
    };
    let mut z = counter.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    Ok(z ^ (z >> 31))
}

#[cfg(not(target_family = "wasm"))]
fn cached_tz_offset_minutes() -> i32 {
    use std::sync::atomic::{AtomicI32, AtomicI64};
    static CACHED_MIN: AtomicI64 = AtomicI64::new(i64::MIN);
    static CACHED_OFFSET: AtomicI32 = AtomicI32::new(0);
    let now = nanocode_platform::system_time();
    let minute = now
        .duration_since(nanocode_platform::UNIX_EPOCH)
        .map_or(0, |d| (d.as_secs() / 60) as i64);
    if CACHED_MIN.load(Ordering::Relaxed) == minute {
        return CACHED_OFFSET.load(Ordering::Relaxed);
    }
    let offset = nanocode_platform::utc_offset_seconds(now) / 60;
    CACHED_OFFSET.store(offset, Ordering::Relaxed);
    CACHED_MIN.store(minute, Ordering::Relaxed);
    offset
}

#[derive(Clone, Copy)]
enum Phase {
    Running,
    Idle(Option<Instant>),
}

enum Body {
    Awake(Instance),
    Parked(Parked),
}

enum Ran {
    Sliced,
    Idle,
    Finished,
    Interrupted,
}

enum Idle {
    Busy,
    Finished,
    Wake,
    Park,
    Quiet(Option<Duration>),
}

enum ToolResultPayload {
    Json(String),
    Value(serde_json::Value),
}

impl ToolResultPayload {
    fn into_json(self) -> Result<String, String> {
        match self {
            Self::Json(s) => Ok(s),
            Self::Value(v) => serde_json::to_string(&v)
                .map_err(|e| format!("failed to serialize tool result: {e}")),
        }
    }
}

fn write_value_to_builder(
    val: &serde_json::Value,
    b: &mut djs_embed::HeapBuilder<'_>,
) -> Result<(), djs_embed::HeapError> {
    match val {
        serde_json::Value::Null => b.push_null(),
        serde_json::Value::Bool(v) => b.push_bool(*v),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                b.push_i64(i);
            } else if let Some(u) = n.as_u64() {
                b.push_u64(u);
            } else {
                b.push_f64(n.as_f64().unwrap_or(0.0));
            }
        }
        serde_json::Value::String(s) => return b.push_str(s),
        serde_json::Value::Array(arr) => {
            b.start_array(arr.len());
            for item in arr {
                write_value_to_builder(item, b)?;
            }
            return b.end_array();
        }
        serde_json::Value::Object(map) => {
            b.start_object(map.len());
            for (k, v) in map {
                b.key(k)?;
                write_value_to_builder(v, b)?;
            }
            return b.end_object();
        }
    }
    Ok(())
}

fn parked() -> String {
    "the embedded Code Mode cell is parked".to_owned()
}

fn failure(error: djs_embed::Error) -> String {
    format!("embedded Code Mode execution failed: {error}")
}

fn check_oom<T>(
    state: &mut ExecutionState,
    res: Result<T, djs_embed::Error>,
) -> Result<Option<T>, String> {
    match res {
        Ok(v) => Ok(Some(v)),
        Err(djs_embed::Error::OutOfMemory) => {
            state.send_terminal(Some(OUT_OF_MEMORY.to_owned()));
            Ok(None)
        }
        Err(e) => Err(failure(e)),
    }
}

fn ended(state: &mut ExecutionState, error: Option<String>) -> Result<Ran, String> {
    if let Replaying::Diverged(reason) = state.replaying(true) {
        state.send(RuntimeEvent::Diverged {
            cell_id: state.execution_id,
            reason,
        });
    } else {
        state.send_terminal(error);
    }
    Ok(Ran::Finished)
}

struct Machine {
    body: Body,
    prepared: Arc<Prepared>,
    interrupt: Interrupt,
    pump: Option<CallId>,
    phase: Phase,
    results: VecDeque<(u64, ToolResultPayload, bool)>,
    held: bool,
    blocked: Option<u64>,
    settled: Option<bool>,
    slices: u64,
}

impl Machine {
    fn awake_mut(&mut self) -> Result<&mut Instance, String> {
        match &mut self.body {
            Body::Awake(i) => Ok(i),
            Body::Parked(_) => Err(parked()),
        }
    }

    fn mark_running(&mut self, checkpoint: bool) {
        self.phase = Phase::Running;
        self.settled = Some(checkpoint);
        self.slices = 0;
    }

    fn run(&mut self, state: &mut ExecutionState) -> Result<Ran, String> {
        let Body::Awake(instance) = &mut self.body else {
            return Err(parked());
        };
        let (slice, started) = (instance.limits().slice, instance.fuel_used());
        loop {
            let step = match instance.step() {
                Ok(step) => step,
                Err(djs_embed::Error::OutOfMemory) => {
                    state.send_terminal(Some(OUT_OF_MEMORY.to_owned()));
                    return Ok(Ran::Finished);
                }
                Err(djs_embed::Error::Interrupted) => return Ok(Ran::Interrupted),
                Err(e) => return Err(failure(e)),
            };
            match step {
                Step::Yield => return Ok(Ran::Sliced),
                Step::HostCall(id) => {
                    let mut call = instance.host_call(id).map_err(failure)?;
                    match state.host_call(&call) {
                        Ok(Reply::Block(tool)) => {
                            if let Some(t) = state.pending_tools.get_mut(&tool) {
                                t.call = Some(call.id());
                            }
                            state.flush_text();
                            self.blocked = Some(tool);
                            self.phase = Phase::Idle(None);
                            return Ok(Ran::Idle);
                        }
                        Ok(Reply::Promise(tool)) => {
                            let promise = call.reply_promise().map_err(failure)?;
                            if let Some(t) = state.pending_tools.get_mut(&tool) {
                                t.call = Some(promise);
                            }
                        }
                        reply => {
                            if let Ok(Reply::Settle {
                                call: target,
                                fulfilled,
                                handled,
                            }) = reply
                            {
                                call.settle_with_arg(target, 1, fulfilled, handled)
                                    .map_err(failure)?;
                            }
                            let value = match &reply {
                                Ok(Reply::Number(n)) => Ok(Value::Number(*n)),
                                Ok(Reply::Text(t)) => Ok(Value::Str(t)),
                                Ok(Reply::Lossy(b)) => Ok(Value::Utf8(b)),
                                Ok(Reply::Bytes(b)) => Ok(Value::Bytes(b)),
                                Ok(_) => Ok(Value::Undefined),
                                Err(throw) => Err(throw.clone()),
                            };
                            call.reply(value).map_err(failure)?;
                        }
                    }
                    if let Some(error) = state.exited.take() {
                        instance.abort();
                        return ended(state, error);
                    }
                    if instance.fuel_used().saturating_sub(started) >= slice {
                        return Ok(Ran::Sliced);
                    }
                }
                Step::Wait(started) => {
                    for id in started {
                        if instance.host_call(id).map_err(failure)?.fn_id() == NEXT {
                            self.pump = Some(id);
                        }
                    }
                    let pump = self.pump.ok_or_else(|| {
                        "the embedded Code Mode bootstrap is not waiting for input".to_owned()
                    })?;
                    if instance.resolve_unhandled(pump).map_err(failure)? > 0 {
                        self.pump = None;
                        continue;
                    }
                    if let Some(error) = state.settling.take() {
                        instance.abort();
                        return ended(state, error);
                    }
                    state.flush_text();
                    self.phase = Phase::Idle(None);
                    return Ok(Ran::Idle);
                }
                Step::Done => {
                    let res = instance.result().map_err(failure)?;
                    let mut error = (!(res.is_undefined() || res.is_null()))
                        .then(|| {
                            res.as_str()
                                .map(std::borrow::Cow::into_owned)
                                .ok_or_else(|| {
                                    "embedded Code Mode returned a result that is not text"
                                        .to_owned()
                                })
                        })
                        .transpose()?;
                    if error.is_none() {
                        error = instance.take_unhandled_rejection().map_err(failure)?;
                    }
                    return ended(state, error);
                }
            }
        }
    }

    fn deliver(&mut self, value: Value<'_>, checkpoint: bool) -> Result<(), String> {
        let pump = self.pump.take().ok_or_else(|| {
            "the embedded Code Mode bootstrap is not waiting for input".to_owned()
        })?;
        self.awake_mut()?
            .resolve(pump, Ok(value))
            .map_err(failure)?;
        self.mark_running(checkpoint);
        Ok(())
    }

    fn deliver_encoded(
        &mut self,
        state: &mut ExecutionState,
        id: u64,
        encoded: &str,
        success: bool,
        in_batch: bool,
    ) -> Result<Option<Idle>, String> {
        let tool = state.resolve_tool(id, encoded, success)?;
        let call = tool
            .call
            .ok_or_else(|| format!("embedded Code Mode has no promise for tool call {id}"))?;
        if self.blocked == Some(id) {
            self.awake_mut()?
                .resolve(
                    call,
                    Ok(Value::Object(&[
                        ("ok", Value::Bool(success)),
                        ("value", Value::Str(encoded)),
                    ])),
                )
                .map_err(failure)?;
            self.blocked = None;
            self.mark_running(false);
            return Ok(Some(Idle::Busy));
        }
        if success {
            let res = self.awake_mut()?.resolve_json(call, encoded);
            match check_oom(state, res)? {
                None => return Ok(Some(Idle::Finished)),
                Some(true) if in_batch => return Ok(None),
                Some(true) => {
                    self.mark_running(false);
                    return Ok(Some(Idle::Busy));
                }
                Some(false) => {}
            }
        }
        state.settles.insert(id, (call, tool.host));
        self.deliver(
            Value::Object(&[
                ("id", Value::Number(id as f64)),
                ("ok", Value::Bool(success)),
                ("value", Value::Str(encoded)),
                ("name", Value::Str(&tool.name)),
            ]),
            false,
        )?;
        Ok(Some(Idle::Busy))
    }

    fn deliver_batch(&mut self, state: &mut ExecutionState) -> Result<Idle, String> {
        let mut delivered = false;
        while let Some((id, payload, success)) = self.results.pop_front() {
            if let ToolResultPayload::Value(ref val) = payload
                && success
                && !state.journaling()
            {
                let call = state.resolve_tool(id, "", true)?.call.ok_or_else(|| {
                    format!("embedded Code Mode has no promise for tool call {id}")
                })?;
                let res = self
                    .awake_mut()?
                    .resolve_with_builder(call, |b| write_value_to_builder(val, b));
                if check_oom(state, res)?.is_none() {
                    return Ok(Idle::Finished);
                }
                delivered = true;
            } else {
                let encoded = payload.into_json()?;
                if let Some(idle) = self.deliver_encoded(state, id, &encoded, success, true)? {
                    return Ok(idle);
                }
                delivered = true;
            }
        }
        if delivered {
            self.mark_running(false);
        }
        Ok(Idle::Busy)
    }

    fn deliver_timeout(&mut self, state: &mut ExecutionState, id: u64) -> Result<(), String> {
        if state.fire_timeout(id) {
            self.deliver(Value::Number(id as f64), true)?;
        }
        Ok(())
    }

    fn idle(&mut self, state: &mut ExecutionState) -> Result<Idle, String> {
        if matches!(self.body, Body::Parked(_)) && !self.held && !self.results.is_empty() {
            return Ok(Idle::Wake);
        }
        match state.replaying(false) {
            Replaying::Live => {}
            Replaying::Diverged(reason) => {
                state.send(RuntimeEvent::Diverged {
                    cell_id: state.execution_id,
                    reason,
                });
                return Ok(Idle::Finished);
            }
            Replaying::Input(JournalEntry::Result {
                id,
                encoded,
                success,
            }) => {
                let idle = self
                    .deliver_encoded(state, id, &encoded, success, false)?
                    .unwrap_or(Idle::Busy);
                self.settled = Some(true);
                return Ok(idle);
            }
            Replaying::Input(JournalEntry::Timer { id }) => {
                self.deliver_timeout(state, id)?;
                return Ok(Idle::Busy);
            }
            Replaying::Input(_) => return Ok(Idle::Busy),
        }
        if self.held {
            return Ok(if self.parks() {
                Idle::Park
            } else {
                Idle::Quiet(None)
            });
        }
        if let Some(blocked) = self.blocked {
            if let Some(at) = self.results.iter().position(|(id, ..)| *id == blocked) {
                let (id, payload, success) = self.results.remove(at).expect("positioned result");
                let encoded = payload.into_json()?;
                return Ok(self
                    .deliver_encoded(state, id, &encoded, success, false)?
                    .unwrap_or(Idle::Busy));
            }
        } else if !self.results.is_empty() {
            return self.deliver_batch(state);
        }
        if let Some(checkpoint) = self.settled.take() {
            state.send_waiting(checkpoint);
        }
        if !state.events.is_empty() {
            return Ok(Idle::Busy);
        }
        if self.blocked.is_some() {
            return Ok(Idle::Quiet(None));
        }
        let timer = state.next_timeout_wait();
        if self.parks() && state.pending_tools.is_empty() && timer.is_none_or(|t| t >= PARK_AFTER) {
            return Ok(Idle::Park);
        }
        let now = nanocode_platform::now();
        if matches!(self.phase, Phase::Idle(None)) {
            self.phase = Phase::Idle(Some(now));
        }
        let park = self
            .park_due()
            .map(|due| due.saturating_duration_since(now));
        Ok(Idle::Quiet(timer.into_iter().chain(park).min()))
    }

    fn parks(&self) -> bool {
        match &self.body {
            Body::Awake(i) if self.blocked.is_none() => {
                let image = i.snapshot().image_len();
                i.heap_used().saturating_sub(image) < image
            }
            _ => false,
        }
    }

    fn park_due(&self) -> Option<Instant> {
        match self.phase {
            Phase::Idle(Some(since)) if self.parks() => since.checked_add(PARK_AFTER),
            _ => None,
        }
    }
}

pub struct EmbeddedHost {
    state: ExecutionState,
    machine: Option<Machine>,
    failure: Option<String>,
    typecheck: bool,
}

impl EmbeddedHost {
    pub fn spawn() -> Result<Self, String> {
        Ok(Self {
            state: ExecutionState::default(),
            machine: None,
            failure: None,
            typecheck: typecheck_enabled(),
        })
    }

    pub const fn with_typecheck(mut self, enabled: bool) -> Self {
        self.typecheck = enabled;
        self
    }

    pub const fn set_typecheck(&mut self, enabled: bool) {
        self.typecheck = enabled;
    }

    pub const fn typecheck(&self) -> bool {
        self.typecheck
    }

    pub async fn spawn_available() -> Result<Self, String> {
        Self::spawn()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_cell(
        &mut self,
        execution_id: u64,
        source: &str,
        stored: HashMap<String, Arc<RawValue>>,
        tools: Arc<CellTools>,
        prelude: Option<Arc<str>>,
        journaling: Option<CellJournaling>,
        interrupt: Interrupt,
    ) -> Result<(), String> {
        self.machine = None;
        let pre_err = crate::precheck::precheck_source(source, &tools)
            .err()
            .or_else(|| {
                self.typecheck
                    .then(|| crate::typecheck::typecheck_source(source, &tools).err())
                    .flatten()
                    .map(|type_err| {
                        prepared(&tools, prelude.as_ref())
                            .ok()
                            .and_then(|p| p.instance().ok())
                            .and_then(|mut i| i.check_async_body_syntax(source).err())
                            .unwrap_or(type_err)
                    })
            });
        let prep = match pre_err {
            Some(msg) => Err(Unprepared::Prelude(msg)),
            None => prepared(&tools, prelude.as_ref()),
        };
        self.state.begin(execution_id, stored, tools, journaling);
        let prepared = match prep {
            Ok(p) => p,
            Err(Unprepared::Prelude(message)) => {
                self.state.send(RuntimeEvent::Error {
                    cell_id: execution_id,
                    message,
                    stored: HashMap::new(),
                });
                return Ok(());
            }
            Err(Unprepared::Bootstrap(message)) => return Err(message),
        };
        let seed = random_seed()?;
        let mut instance = prepared.instance().map_err(failure)?;
        instance.set_interrupt(Some(&interrupt)).map_err(failure)?;
        instance.seed_random(seed).map_err(failure)?;
        #[cfg(not(target_family = "wasm"))]
        {
            let tz = cached_tz_offset_minutes();
            if tz != 0 {
                instance.set_time_zone_offset(tz).map_err(failure)?;
            }
        }
        instance
            .start_export_with_checked_async_body(
                BOOTSTRAP_MODULE,
                RUN_CELL,
                source,
                !prepared.prelude_in_cell,
            )
            .map_err(failure)?;
        self.machine = Some(Machine {
            body: Body::Awake(instance),
            prepared,
            interrupt,
            pump: None,
            phase: Phase::Running,
            results: VecDeque::new(),
            held: false,
            blocked: None,
            settled: Some(true),
            slices: 0,
        });
        Ok(())
    }

    pub async fn read_event(&mut self) -> Result<RuntimeEvent, String> {
        loop {
            if let Some(event) = self.state.events.pop_front() {
                return Ok(event);
            }
            if let Some(failure) = self.failure.take() {
                return Err(failure);
            }
            let Some(machine) = self.machine.as_mut() else {
                return std::future::pending().await;
            };
            let quiet = match machine.phase {
                Phase::Running => match machine.run(&mut self.state) {
                    Ok(Ran::Sliced) => {
                        self.sliced().await;
                        continue;
                    }
                    Ok(Ran::Idle) => continue,
                    Ok(Ran::Interrupted) => {
                        self.stop();
                        continue;
                    }
                    Ok(Ran::Finished) => Ok(Idle::Finished),
                    Err(e) => Err(e),
                },
                Phase::Idle(_) => machine.idle(&mut self.state),
            };
            let rested = match quiet {
                Ok(Idle::Busy) => Ok(()),
                Ok(Idle::Finished) => {
                    if let Some(Machine {
                        body: Body::Awake(instance),
                        prepared,
                        ..
                    }) = self.machine.take()
                    {
                        prepared.recycle(instance);
                    }
                    self.state.clear();
                    Ok(())
                }
                Ok(Idle::Wake) => self.transition(false),
                Ok(Idle::Park) => self.transition(true),
                Ok(Idle::Quiet(None)) => return std::future::pending().await,
                Ok(Idle::Quiet(Some(wait))) => {
                    nanocode_platform::sleep(wait).await;
                    self.rested()
                }
                Err(e) => Err(e),
            };
            if let Err(error) = rested {
                nanocode_trace::error!(target: "nanocode_code_mode", %error, "an embedded Code Mode cell stopped");
                self.stop();
                self.failure = Some(error);
            }
        }
    }

    fn rested(&mut self) -> Result<(), String> {
        let now = nanocode_platform::now();
        if let Some(id) = self.state.next_due_timeout(now) {
            self.transition(false)?;
            if let Some(m) = self.machine.as_mut() {
                m.deliver_timeout(&mut self.state, id)?;
            }
            return Ok(());
        }
        if self
            .machine
            .as_ref()
            .and_then(Machine::park_due)
            .is_some_and(|due| due <= now)
        {
            self.transition(true)?;
        }
        Ok(())
    }

    fn transition(&mut self, park: bool) -> Result<(), String> {
        let Some(mut m) = self.machine.take() else {
            return Ok(());
        };
        m.body = match (park, m.body) {
            (true, Body::Awake(instance)) => {
                let (parked, spare) = instance.park().map_err(failure)?;
                if let Some(spare) = spare {
                    m.prepared.keep(spare);
                }
                Body::Parked(parked)
            }
            (false, Body::Parked(parked)) => {
                let mut instance = match m.prepared.spare() {
                    Some(spare) => parked.resume_in(spare),
                    None => parked.resume(),
                }
                .map_err(failure)?;
                instance
                    .set_interrupt(Some(&m.interrupt))
                    .map_err(failure)?;
                Body::Awake(instance)
            }
            (_, body) => body,
        };
        self.machine = Some(m);
        Ok(())
    }

    async fn sliced(&mut self) {
        if self.machine.as_mut().is_some_and(|m| {
            m.slices += 1;
            m.slices >= INTERRUPT_CHECKS.load(Ordering::Relaxed)
        }) {
            self.state.send_terminal(Some(EXHAUSTED.to_owned()));
            self.stop();
        }
        #[cfg(not(target_family = "wasm"))]
        nanocode_executor::yield_now().await;
    }

    fn stop(&mut self) {
        self.machine = None;
        self.state.clear();
    }

    fn push_result(
        &mut self,
        execution_id: u64,
        id: u64,
        payload: ToolResultPayload,
        success: bool,
    ) {
        if self.state.execution_id == execution_id
            && let Some(m) = self.machine.as_mut()
        {
            m.results.push_back((id, payload, success));
        }
    }

    pub fn send_tool_result(
        &mut self,
        execution_id: u64,
        id: u64,
        encoded: String,
        success: bool,
    ) -> Result<(), String> {
        self.push_result(execution_id, id, ToolResultPayload::Json(encoded), success);
        Ok(())
    }

    pub fn send_tool_result_value(
        &mut self,
        execution_id: u64,
        id: u64,
        value: serde_json::Value,
        success: bool,
    ) -> Result<(), String> {
        self.push_result(execution_id, id, ToolResultPayload::Value(value), success);
        Ok(())
    }

    pub fn hold(&mut self, execution_id: u64) -> Result<(), String> {
        if self.state.execution_id == execution_id
            && let Some(m) = self.machine.as_mut()
            && !m.held
        {
            m.held = true;
            self.state.send(RuntimeEvent::Held {
                cell_id: execution_id,
            });
        }
        Ok(())
    }

    pub const fn release(&mut self, execution_id: u64) -> Result<(), String> {
        if self.state.execution_id == execution_id
            && let Some(m) = self.machine.as_mut()
            && m.held
        {
            m.held = false;
            m.settled = Some(false);
        }
        Ok(())
    }

    pub async fn terminate(&mut self) {
        self.stop();
    }

    pub fn take_stored(&mut self) -> HashMap<String, Arc<RawValue>> {
        std::mem::take(&mut self.state.written)
    }
}
