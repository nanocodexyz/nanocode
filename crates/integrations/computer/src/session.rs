use crate::stream::{CaptureSource, ControlGate, InterruptReason, LatencySummary, sim};
use nanocode_sync::Atom;
use serde_json::{Value, json};
use std::sync::Arc;

pub const TURBO_CAPTURE_FPS: u32 = 60;
pub const TURBO_WAIT_BUDGET_MS: u64 = 550;
pub const TURBO_KEY_WAIT_MS: u64 = 90;
pub const TURBO_POINTER_WAIT_MS: u64 = 220;
pub const SIDEBAND_MAX_BYTES: usize = 1024 * 1024;
pub const CONTEXT_APPEND_MAX_BYTES: usize = 500;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HudEvent {
    SessionStarted {
        model: String,
        transport: String,
        pid: i64,
        window_id: u32,
    },
    FrameCaptured {
        seq: u64,
        source: CaptureSource,
        changed: bool,
        latency_ms: u64,
        dropped_superseded: u64,
    },
    ActionDispatched {
        step: u64,
        tool: String,
        fused_observe: bool,
        elapsed_ms: u64,
    },
    SteerApplied {
        kind: String,
        summary: String,
    },
    Interrupted {
        reason: InterruptReason,
    },
    FocusLost {
        expected_pid: i64,
        actual_pid: Option<i64>,
    },
    Completed {
        steps: u64,
        driver_latency: LatencySummary,
        model_latency: LatencySummary,
        summary: String,
    },
    Error {
        message: String,
    },
}

impl HudEvent {
    #[must_use]
    pub fn format_line(&self) -> String {
        match self {
            Self::SessionStarted {
                model,
                transport,
                pid,
                window_id,
            } => {
                format!(
                    "[cua] start model={model} transport={transport} pid={pid} window={window_id}"
                )
            }
            Self::FrameCaptured {
                seq,
                source,
                changed,
                latency_ms,
                dropped_superseded,
            } => format!(
                "[cua] frame seq={seq} src={} changed={changed} lat={latency_ms}ms dropped={dropped_superseded}",
                source.name()
            ),
            Self::ActionDispatched {
                step,
                tool,
                fused_observe,
                elapsed_ms,
            } => {
                format!(
                    "[cua] act step={step} tool={tool} fused={fused_observe} elapsed={elapsed_ms}ms"
                )
            }
            Self::SteerApplied { kind, summary } => {
                format!("[cua] steer kind={kind} text={summary}")
            }
            Self::Interrupted { reason } => {
                format!("[cua] STOP interrupted={} (zero replay)", reason.name())
            }
            Self::FocusLost {
                expected_pid,
                actual_pid,
            } => {
                format!(
                    "[cua] FOCUS-LOST expected_pid={expected_pid} actual_pid={actual_pid:?} (refused)"
                )
            }
            Self::Completed {
                steps,
                driver_latency,
                model_latency,
                summary,
            } => format!(
                "[cua] done steps={steps} driver_p50={}ms model_p50={}ms: {summary}",
                driver_latency.p50_ms, model_latency.p50_ms
            ),
            Self::Error { message } => format!("[cua] error: {message}"),
        }
    }

    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::SessionStarted {
                model,
                transport,
                pid,
                window_id,
            } => json!({
                "event": "session_started", "model": model, "transport": transport, "pid": pid, "window_id": window_id
            }),
            Self::FrameCaptured {
                seq,
                source,
                changed,
                latency_ms,
                dropped_superseded,
            } => json!({
                "event": "frame_captured", "seq": seq, "source": source.name(), "changed": changed,
                "latency_ms": latency_ms, "dropped_superseded": dropped_superseded
            }),
            Self::ActionDispatched {
                step,
                tool,
                fused_observe,
                elapsed_ms,
            } => json!({
                "event": "action_dispatched", "step": step, "tool": tool,
                "fused_observe": fused_observe, "elapsed_ms": elapsed_ms
            }),
            Self::SteerApplied { kind, summary } => {
                json!({"event": "steer_applied", "kind": kind, "summary": summary})
            }
            Self::Interrupted { reason } => {
                json!({"event": "interrupted", "reason": reason.name()})
            }
            Self::FocusLost {
                expected_pid,
                actual_pid,
            } => {
                json!({"event": "focus_lost", "expected_pid": expected_pid, "actual_pid": actual_pid})
            }
            Self::Completed {
                steps,
                driver_latency,
                model_latency,
                summary,
            } => json!({
                "event": "completed", "steps": steps,
                "driver_p50_ms": driver_latency.p50_ms, "driver_p95_ms": driver_latency.p95_ms,
                "model_p50_ms": model_latency.p50_ms, "model_p95_ms": model_latency.p95_ms,
                "summary": summary,
            }),
            Self::Error { message } => json!({"event": "error", "message": message}),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandoffMode {
    Start,
    Steer,
}

impl HandoffMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Steer => "steer",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandoffChannel {
    Speakable,
    Commentary,
}

impl HandoffChannel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Speakable => "speakable",
            Self::Commentary => "commentary",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SidebandCommand {
    Handoff {
        handoff_id: String,
        prompt: String,
    },
    SteerAudio {
        wav_base64: String,
        transcript_fallback: Option<String>,
        consented: bool,
    },
    Interrupt {
        reason: InterruptReason,
    },
    Resume,
    Detach,
}

impl SidebandCommand {
    pub fn parse_json_line(line: &str) -> Result<Self, String> {
        if line.len() > SIDEBAND_MAX_BYTES {
            return Err("sideband message exceeds 1 MiB limit".into());
        }
        let value: Value =
            serde_json::from_str(line).map_err(|e| format!("invalid sideband JSON: {e}"))?;
        let kind = value["type"]
            .as_str()
            .ok_or("sideband message missing type")?;
        match kind {
            "handoff" | "delegation.created" => {
                let handoff_id = value["handoff_id"]
                    .as_str()
                    .or_else(|| value["id"].as_str())
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("handoff requires non-empty handoff_id")?
                    .to_owned();
                let prompt = value["prompt"]
                    .as_str()
                    .or_else(|| value["text"].as_str())
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("handoff requires non-empty prompt")?
                    .to_owned();
                Ok(Self::Handoff { handoff_id, prompt })
            }
            "steer_audio" => Ok(Self::SteerAudio {
                wav_base64: value["wav_base64"]
                    .as_str()
                    .ok_or("steer_audio requires wav_base64")?
                    .to_owned(),
                transcript_fallback: value["transcript_fallback"].as_str().map(str::to_owned),
                consented: value["consented"].as_bool().unwrap_or(false),
            }),
            "interrupt" => Ok(Self::Interrupt {
                reason: InterruptReason::parse_or(
                    value["reason"].as_str(),
                    InterruptReason::UserEscape,
                ),
            }),
            "resume" => Ok(Self::Resume),
            "detach" => Ok(Self::Detach),
            other => Err(format!("unsupported sideband command type {other:?}")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdmitOutcome {
    Accepted {
        handoff_id: String,
        mode: HandoffMode,
        seq: u64,
    },
    DuplicateIgnored(String),
    Retired(String),
    Interrupted(InterruptReason),
}

#[derive(Clone, Debug, Default)]
struct AdmissionState {
    active_handoff_id: Option<String>,
    accepted_ids: Vec<String>,
    retired_reason: Option<String>,
    seq: u64,
    duplicates_blocked: u64,
    retired_blocked: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdmissionStats {
    pub accepted: u64,
    pub duplicates_blocked: u64,
    pub retired_blocked: u64,
    pub retired: bool,
}

pub struct HandoffAdmission {
    state: Atom<AdmissionState>,
}

impl Default for HandoffAdmission {
    fn default() -> Self {
        Self::new()
    }
}

impl HandoffAdmission {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Atom::new(AdmissionState::default()),
        }
    }

    pub fn admit(&self, handoff_id: &str, gate: &ControlGate) -> AdmitOutcome {
        if let Some(reason) = gate.interrupted() {
            return AdmitOutcome::Interrupted(reason);
        }
        self.state.update(|state| {
            if let Some(reason) = &state.retired_reason
                && !sim::mutated(sim::Mutation::AdmitAfterRetire)
            {
                state.retired_blocked += 1;
                return AdmitOutcome::Retired(reason.clone());
            }
            if state.accepted_ids.iter().any(|id| id == handoff_id)
                && !sim::mutated(sim::Mutation::ReplayDuplicateHandoff)
            {
                state.duplicates_blocked += 1;
                return AdmitOutcome::DuplicateIgnored(handoff_id.to_owned());
            }
            let mode = if state.active_handoff_id.is_some() {
                HandoffMode::Steer
            } else {
                HandoffMode::Start
            };
            state.seq += 1;
            state.active_handoff_id = Some(handoff_id.to_owned());
            if state.accepted_ids.len() >= 1024 {
                state.accepted_ids.remove(0);
            }
            state.accepted_ids.push(handoff_id.to_owned());
            AdmitOutcome::Accepted {
                handoff_id: handoff_id.to_owned(),
                mode,
                seq: state.seq,
            }
        })
    }

    pub fn finish(&self, handoff_id: &str) {
        self.state.update(|s| {
            if s.active_handoff_id.as_deref() == Some(handoff_id) {
                s.active_handoff_id = None;
            }
        });
    }

    pub fn retire(&self, reason: impl Into<String>) {
        let reason = reason.into();
        self.state.update(|s| {
            s.active_handoff_id = None;
            s.retired_reason.get_or_insert_with(|| reason.clone());
        });
    }

    #[must_use]
    pub fn active(&self) -> Option<String> {
        self.state.read(|s| s.active_handoff_id.clone())
    }

    #[must_use]
    pub fn stats(&self) -> AdmissionStats {
        self.state.read(|s| AdmissionStats {
            accepted: s.seq,
            duplicates_blocked: s.duplicates_blocked,
            retired_blocked: s.retired_blocked,
            retired: s.retired_reason.is_some(),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChecklistItem {
    pub text: String,
    pub done: bool,
}

pub const SUPPORTED_ANNOTATION_KINDS: [&str; 11] = [
    "text",
    "checklist",
    "highlight",
    "badge",
    "platter",
    "line",
    "arrow",
    "polyline",
    "pen",
    "circle",
    "rect",
];

#[must_use]
pub fn is_supported_annotation_kind(kind: &str) -> bool {
    SUPPORTED_ANNOTATION_KINDS.contains(&kind)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScreenAnnotation {
    pub id: String,
    pub kind: String,
    pub x: f64,
    pub y: f64,
    pub width: Option<f64>,
    pub height: Option<f64>,
    pub text: Option<String>,
    pub items: Vec<ChecklistItem>,
    pub tone: Option<String>,
    pub size: Option<String>,
    pub x2: Option<f64>,
    pub y2: Option<f64>,
    pub radius: Option<f64>,
    pub stroke_width: Option<f64>,
    pub fill: Option<String>,
    pub color: Option<String>,
    pub symbol: Option<String>,
    pub points: Vec<(f64, f64)>,
}

impl ScreenAnnotation {
    #[must_use]
    pub fn to_json(&self) -> Value {
        let items: Vec<Value> = self
            .items
            .iter()
            .map(|i| json!({"text": i.text, "done": i.done}))
            .collect();
        let mut val = json!({
            "id": self.id, "kind": self.kind, "x": self.x, "y": self.y,
            "width": self.width, "height": self.height, "text": self.text,
            "items": items, "tone": self.tone, "size": self.size,
        });
        let obj = val.as_object_mut().expect("json object");
        for (k, v) in [
            ("x2", self.x2),
            ("y2", self.y2),
            ("radius", self.radius),
            ("stroke_width", self.stroke_width),
        ] {
            if let Some(v) = v {
                obj.insert(k.into(), json!(v));
            }
        }
        for (k, v) in [
            ("fill", &self.fill),
            ("color", &self.color),
            ("symbol", &self.symbol),
        ] {
            if let Some(s) = v.as_deref().filter(|s| !s.is_empty()) {
                obj.insert(k.into(), json!(s));
            }
        }
        if !self.points.is_empty() {
            let pts: Vec<Value> = self.points.iter().map(|(x, y)| json!([x, y])).collect();
            obj.insert("points".into(), Value::Array(pts));
        }
        val
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum InkAction {
    Upsert(ScreenAnnotation),
    Erase(String),
    Clear,
}

fn parse_ink_finite(raw: &str, min: f64, max: f64) -> Option<f64> {
    let v = raw.trim().parse::<f64>().ok().filter(|v| v.is_finite())?;
    if sim::mutated(sim::Mutation::CorruptInkCoords) {
        return Some(f64::NAN);
    }
    Some(v.clamp(min, max))
}

fn parse_coords<const N: usize>(token: &str) -> Option<[f64; N]> {
    let mut parts = token.split(',');
    let mut out = [0.0; N];
    for slot in &mut out {
        *slot = parse_ink_finite(parts.next()?, 0.0, 1.0)?;
    }
    parts.next().is_none().then_some(out)
}

fn extract_sf_symbol(text: &str) -> Option<String> {
    let rest = &text[text.find("[[sf:")? + 5..];
    let sym = rest[..rest.find("]]")?].trim();
    (!sym.is_empty()).then(|| sym.to_owned())
}

#[derive(Default)]
struct InkOpts {
    id: Option<String>,
    fill: Option<String>,
    color: Option<String>,
    size: Option<String>,
    radius: Option<f64>,
    stroke_width: Option<f64>,
}

const OPT_FILL: u8 = 1 << 0;
const OPT_TINT: u8 = 1 << 1;
const OPT_RADIUS: u8 = 1 << 2;
const OPT_WIDTH: u8 = 1 << 3;
const OPT_SIZE: u8 = 1 << 4;
const OPT_COLOR_KEY: u8 = 1 << 5;
const OPT_BARE_COLOR: u8 = 1 << 6;

impl InkOpts {
    fn parse(tokens: &[&str], flags: u8) -> Option<Self> {
        let mut opts = Self::default();
        let mut i = 0;
        while i < tokens.len() {
            let key = tokens[i].to_ascii_lowercase();
            let next = || tokens.get(i + 1).copied();
            match key.as_str() {
                "id" => {
                    opts.id = Some(next()?.to_owned());
                    i += 2;
                }
                "fill" if flags & OPT_FILL != 0 => {
                    opts.fill = Some(next()?.to_owned());
                    i += 2;
                }
                "tint" if flags & OPT_TINT != 0 => {
                    opts.fill = Some(next()?.to_owned());
                    i += 2;
                }
                "radius" if flags & OPT_RADIUS != 0 => {
                    opts.radius = Some(parse_ink_finite(next()?, 0.0, 512.0)?);
                    i += 2;
                }
                "width" if flags & OPT_WIDTH != 0 => {
                    opts.stroke_width = Some(parse_ink_finite(next()?, 0.5, 64.0)?);
                    i += 2;
                }
                "size" if flags & OPT_SIZE != 0 => {
                    let v = next()?;
                    if v.parse::<f64>().is_ok_and(|n| !n.is_finite()) {
                        return None;
                    }
                    opts.size = Some(v.to_owned());
                    i += 2;
                }
                "color" if flags & OPT_COLOR_KEY != 0 => {
                    opts.color = Some(next()?.to_owned());
                    i += 2;
                }
                _ => {
                    if flags & OPT_BARE_COLOR != 0 && opts.color.is_none() {
                        opts.color = Some(tokens[i].to_owned());
                    }
                    i += 1;
                }
            }
        }
        Some(opts)
    }
}

#[must_use]
pub fn parse_ink_commands(script: &str) -> Vec<InkAction> {
    if sim::mutated(sim::Mutation::DropInkPrimitives) {
        return Vec::new();
    }
    let mut actions = Vec::new();
    let mut auto_seq: u64 = 0;
    let mut next_id = |id: Option<String>| {
        auto_seq += 1;
        id.unwrap_or_else(|| format!("ink-{auto_seq}"))
    };
    for raw_line in script.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut head = line.split_whitespace();
        let Some(cmd_raw) = head.next() else {
            continue;
        };
        let cmd = cmd_raw.to_ascii_lowercase();
        let ann = match cmd.as_str() {
            "clear" => {
                actions.push(InkAction::Clear);
                continue;
            }
            "erase" => {
                if let Some(id) = head.next().filter(|s| !s.is_empty()) {
                    actions.push(InkAction::Erase(id.to_owned()));
                }
                continue;
            }
            "platter" | "rect" => {
                let Some([x1, y1, x2, y2]) = head.next().and_then(parse_coords) else {
                    continue;
                };
                let rest: Vec<&str> = head.collect();
                let flags = if cmd == "platter" {
                    OPT_FILL | OPT_TINT | OPT_RADIUS
                } else {
                    OPT_FILL | OPT_WIDTH | OPT_BARE_COLOR
                };
                let Some(opts) = InkOpts::parse(&rest, flags) else {
                    continue;
                };
                ScreenAnnotation {
                    id: next_id(opts.id),
                    kind: cmd,
                    x: x1,
                    y: y1,
                    width: Some((x2 - x1).abs()),
                    height: Some((y2 - y1).abs()),
                    x2: Some(x2),
                    y2: Some(y2),
                    radius: opts.radius,
                    stroke_width: opts.stroke_width,
                    fill: opts.fill,
                    color: opts.color,
                    ..ScreenAnnotation::default()
                }
            }
            "label" => {
                let Some((meta, text_part)) = line[cmd_raw.len()..].trim_start().split_once(':')
                else {
                    continue;
                };
                let text = text_part.trim();
                let mut tokens = meta.split_whitespace();
                let Some([x, y]) = (!text.is_empty())
                    .then(|| tokens.next().and_then(parse_coords))
                    .flatten()
                else {
                    continue;
                };
                let rest: Vec<&str> = tokens.collect();
                let Some(opts) = InkOpts::parse(&rest, OPT_SIZE | OPT_COLOR_KEY | OPT_BARE_COLOR)
                else {
                    continue;
                };
                ScreenAnnotation {
                    id: next_id(opts.id),
                    kind: "text".into(),
                    x,
                    y,
                    text: Some(text.to_owned()),
                    size: opts.size,
                    color: opts.color,
                    symbol: extract_sf_symbol(text),
                    ..ScreenAnnotation::default()
                }
            }
            "line" | "arrow" => {
                let Some([x1, y1, x2, y2]) = head.next().and_then(parse_coords) else {
                    continue;
                };
                let rest: Vec<&str> = head.collect();
                let Some(opts) = InkOpts::parse(&rest, OPT_WIDTH | OPT_BARE_COLOR) else {
                    continue;
                };
                ScreenAnnotation {
                    id: next_id(opts.id),
                    kind: cmd,
                    x: x1,
                    y: y1,
                    x2: Some(x2),
                    y2: Some(y2),
                    stroke_width: opts.stroke_width,
                    color: opts.color,
                    ..ScreenAnnotation::default()
                }
            }
            "polyline" | "pen" => {
                let tokens: Vec<&str> = head.collect();
                let split = tokens.iter().take_while(|t| t.contains(',')).count();
                let Some(points) = tokens[..split]
                    .iter()
                    .map(|t| parse_coords::<2>(t).map(|[x, y]| (x, y)))
                    .collect::<Option<Vec<_>>>()
                    .filter(|pts| pts.len() >= 2)
                else {
                    continue;
                };
                let Some(opts) = InkOpts::parse(&tokens[split..], OPT_WIDTH | OPT_BARE_COLOR)
                else {
                    continue;
                };
                let (x, y) = points[0];
                let (x2, y2) = points[points.len() - 1];
                ScreenAnnotation {
                    id: next_id(opts.id),
                    kind: cmd,
                    x,
                    y,
                    x2: Some(x2),
                    y2: Some(y2),
                    stroke_width: opts.stroke_width,
                    color: opts.color,
                    points,
                    ..ScreenAnnotation::default()
                }
            }
            "circle" => {
                let Some([cx, cy, r]) = head.next().and_then(parse_coords) else {
                    continue;
                };
                let rest: Vec<&str> = head.collect();
                let Some(opts) = InkOpts::parse(&rest, OPT_FILL | OPT_WIDTH | OPT_BARE_COLOR)
                else {
                    continue;
                };
                ScreenAnnotation {
                    id: next_id(opts.id),
                    kind: "circle".into(),
                    x: cx,
                    y: cy,
                    radius: Some(r),
                    stroke_width: opts.stroke_width,
                    fill: opts.fill,
                    color: opts.color,
                    ..ScreenAnnotation::default()
                }
            }
            _ => continue,
        };
        actions.push(InkAction::Upsert(ann));
    }
    actions
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveSnapshot {
    pub active: bool,
    pub session_id: String,
    pub pid: Option<i64>,
    pub window_id: Option<u32>,
    pub app_name: String,
    pub bundle_id: String,
    pub pill_label: String,
    pub step_summary: String,
    pub cursor_x: Option<f64>,
    pub cursor_y: Option<f64>,
    pub frame_seq: u64,
    pub frame_width: u32,
    pub frame_height: u32,
    pub frame_jpeg: Option<Arc<[u8]>>,
    pub annotations: Vec<ScreenAnnotation>,
    pub interrupted: Option<InterruptReason>,
    pub updated_ms: u64,
}

impl LiveSnapshot {
    #[must_use]
    pub fn meta_json(&self) -> Value {
        let annotations: Vec<Value> = self
            .annotations
            .iter()
            .map(ScreenAnnotation::to_json)
            .collect();
        let pill = if self.pill_label.is_empty() {
            &self.step_summary
        } else {
            &self.pill_label
        };
        let interrupted = self.interrupted.map(InterruptReason::name);
        json!({
            "active": self.active, "session_id": self.session_id,
            "pid": self.pid, "window_id": self.window_id,
            "app": self.app_name, "app_name": self.app_name, "bundle_id": self.bundle_id,
            "pill_label": pill, "step_line": self.step_summary, "step_summary": self.step_summary,
            "cursor": self.cursor_x.zip(self.cursor_y).map(|(x, y)| json!({"x": x, "y": y})),
            "cursor_x": self.cursor_x, "cursor_y": self.cursor_y,
            "frame_seq": self.frame_seq, "frame_width": self.frame_width, "frame_height": self.frame_height,
            "frame_bytes": self.frame_jpeg.as_ref().map_or(0, |b| b.len()),
            "annotations": annotations,
            "interrupted": interrupted, "interrupted_reason": interrupted,
            "updated_ms": self.updated_ms,
        })
    }
}

pub struct LiveHud {
    state: Atom<LiveSnapshot>,
}

impl Default for LiveHud {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveHud {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Atom::new(LiveSnapshot::default()),
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> LiveSnapshot {
        self.state.read(Clone::clone)
    }

    pub fn record_step(&self, step: &LiveStep<'_>) {
        self.state.update(|snap| {
            snap.active = true;
            step.session_id.clone_into(&mut snap.session_id);
            snap.pid = step.pid;
            snap.window_id = step.window_id;
            step.app_name.clone_into(&mut snap.app_name);
            step.bundle_id.clone_into(&mut snap.bundle_id);
            step.step_summary.clone_into(&mut snap.step_summary);
            snap.cursor_x = step.cursor.map(|(x, _)| x);
            snap.cursor_y = step.cursor.map(|(_, y)| y);
            snap.interrupted = None;
            snap.updated_ms = step.updated_ms;
        });
    }

    pub fn record_frame(
        &self,
        seq: u64,
        width: u32,
        height: u32,
        jpeg: Arc<[u8]>,
        updated_ms: u64,
    ) {
        self.state.update(|snap| {
            if seq >= snap.frame_seq {
                snap.frame_seq = seq;
                snap.frame_width = width;
                snap.frame_height = height;
                snap.frame_jpeg = Some(Arc::clone(&jpeg));
                snap.updated_ms = updated_ms;
            }
        });
    }

    pub fn record_interrupt(&self, reason: InterruptReason, updated_ms: u64) {
        self.state.update(|snap| {
            snap.interrupted = Some(reason);
            snap.cursor_x = None;
            snap.cursor_y = None;
            snap.step_summary = format!("Interrupted ({})", reason.name());
            snap.updated_ms = updated_ms;
        });
    }

    pub fn clear_interrupt(&self, updated_ms: u64) {
        self.state.update(|snap| {
            snap.interrupted = None;
            snap.updated_ms = updated_ms;
        });
    }

    pub fn set_pill_label(&self, label: &str, updated_ms: u64) {
        self.state.update(|snap| {
            snap.active = true;
            label.trim().clone_into(&mut snap.pill_label);
            snap.updated_ms = updated_ms;
        });
    }

    pub fn upsert_annotation(&self, annotation: ScreenAnnotation, updated_ms: u64) {
        self.state.update(|snap| {
            snap.active = true;
            if let Some(existing) = snap.annotations.iter_mut().find(|a| a.id == annotation.id) {
                *existing = annotation.clone();
            } else {
                if snap.annotations.len() >= 16 {
                    snap.annotations.remove(0);
                }
                snap.annotations.push(annotation.clone());
            }
            snap.updated_ms = updated_ms;
        });
    }

    pub fn remove_annotation(&self, id: &str, updated_ms: u64) {
        self.state.update(|snap| {
            snap.annotations.retain(|a| a.id != id);
            snap.updated_ms = updated_ms;
        });
    }

    pub fn clear_annotations(&self, updated_ms: u64) {
        self.state.update(|snap| {
            snap.annotations.clear();
            snap.updated_ms = updated_ms;
        });
    }

    pub fn end_turn(&self, session_id: &str, updated_ms: u64) {
        self.state.update(|snap| {
            if session_id.is_empty() || snap.session_id == session_id {
                snap.active = false;
                snap.cursor_x = None;
                snap.cursor_y = None;
                snap.step_summary = "Idle".into();
                snap.pill_label.clear();
                snap.annotations.clear();
                snap.updated_ms = updated_ms;
            }
        });
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LiveStep<'a> {
    pub session_id: &'a str,
    pub pid: Option<i64>,
    pub window_id: Option<u32>,
    pub app_name: &'a str,
    pub bundle_id: &'a str,
    pub step_summary: &'a str,
    pub cursor: Option<(f64, f64)>,
    pub updated_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardGuard {
    previous: Option<String>,
    pasted: String,
}

impl ClipboardGuard {
    #[must_use]
    pub fn new(previous: Option<String>, pasted: &str) -> Self {
        Self {
            previous,
            pasted: pasted.to_owned(),
        }
    }

    #[must_use]
    pub fn restore_value(&self, current: Option<&str>) -> Option<&str> {
        if sim::mutated(sim::Mutation::ClobberClipboardOnPaste) {
            return None;
        }
        let prev = self.previous.as_deref()?;
        (current == Some(self.pasted.as_str())).then_some(prev)
    }
}
