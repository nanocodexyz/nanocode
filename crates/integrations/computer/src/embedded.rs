use crate::{
    App, AppIdentity, Button, Chord, Direction, Leases, Modifiers, Policy,
    macos::{
        self,
        capture::{CaptureHub, CaptureRequest},
    },
    session::{
        ChecklistItem, InkAction, LiveHud, LiveSnapshot, LiveStep, ScreenAnnotation,
        TURBO_CAPTURE_FPS, TURBO_WAIT_BUDGET_MS, parse_ink_commands,
    },
    stream::{
        ActionFence, BATCH_STEPS_MAX, CachedWindow, ControlGate, DesktopMode, FocusTarget, Frame,
        Freshness, InterruptReason, TargetCache, check_deadline, step_line,
        validate_hold_duration_ms, validate_wait_budget_ms,
    },
};
use nanocode_io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use nanocode_mcp::RpcError;
use nanocode_sync::{Atom, mpsc, oneshot};
use nanocode_sys::base64::STANDARD;
use serde_json::{Map, Value, json};
use std::{
    any::Any,
    collections::HashMap,
    panic::AssertUnwindSafe,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

const PROTOCOL_VERSION: &str = "2025-06-18";
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INTERNAL_ERROR: i64 = -32603;
const SHIM_THREAD: &str = "nanocode-cua-driver";
const MAX_SCREENSHOT_B64: usize = 2_000_000;
const STOPPED: &str = "Computer use stopped; whether the action took effect is unknown.";
const NO_WINDOW_PLACE: &str = "window has no place on screen, so nothing ran.";

type Job<S> = Box<dyn FnOnce(&mut S) + Send>;
type Finished<R> = oneshot::Receiver<Result<R, Box<dyn Any + Send>>>;

struct Worker<S> {
    jobs: mpsc::UnboundedSender<Job<S>>,
}

impl<S: Send + 'static> Worker<S> {
    fn spawn(name: &str, mut state: S) -> std::io::Result<Self> {
        let (jobs, mut received) = mpsc::unbounded_channel::<Job<S>>();
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                while let Some(job) = received.blocking_recv() {
                    job(&mut state);
                }
            })?;
        Ok(Self { jobs })
    }

    async fn run<R: Send + 'static>(
        self: &Arc<Self>,
        queued: Option<Duration>,
        job: impl FnOnce(&mut S) -> R + Send + 'static,
    ) -> Result<Finished<R>, ()> {
        let (started, mut start) = oneshot::channel();
        let (finished, finish) = oneshot::channel();
        let kept = Arc::clone(self);
        let job: Job<S> = Box::new(move |state| {
            let _kept = kept;
            if started.send(()).is_err() {
                return;
            }
            let ran = std::panic::catch_unwind(AssertUnwindSafe(|| job(state)));
            drop(finished.send(ran));
        });
        self.jobs.send(job).map_err(|_| ())?;
        let started = match queued {
            Some(q) => nanocode_platform::timeout(q, &mut start).await,
            None => Ok((&mut start).await),
        };
        match started {
            Ok(Ok(())) => Ok(finish),
            Ok(Err(_)) => Err(()),
            Err(_) => {
                start.close();
                start.try_recv().map(|()| finish).map_err(|_| ())
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Permissions {
    pub accessibility: bool,
    pub screen_recording: bool,
}

pub fn permissions() -> Permissions {
    Permissions {
        accessibility: macos::trusted(),
        screen_recording: macos::screen_recording(),
    }
}

pub fn request_permissions() -> Permissions {
    Permissions {
        accessibility: macos::request_trust(),
        screen_recording: macos::request_screen_recording(),
    }
}

pub async fn app_permissions(app: &Path, request: bool) -> Result<Permissions, String> {
    let (reader, mut writer) = crate::bundle::launch(app).await?.into_split();
    let payload = json!({
        "jsonrpc": "2.0", "id": 1, "method": "nanocode/permissions",
        "params": {"request": request},
    });
    let mut line = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    line.push('\n');
    writer
        .write_all(line.as_bytes())
        .await
        .map_err(|e| format!("write to {} failed: {e}", app.display()))?;
    writer
        .flush()
        .await
        .map_err(|e| format!("flush to {} failed: {e}", app.display()))?;
    let reply = BufReader::new(reader)
        .lines()
        .next_line()
        .await
        .map_err(|e| format!("read from {} failed: {e}", app.display()))?
        .ok_or_else(|| format!("{} closed before answering permissions", app.display()))?;
    let parsed: Value = serde_json::from_str(&reply)
        .map_err(|e| format!("bad JSON from {}: {e}", app.display()))?;
    let granted = &parsed["result"];
    let flag = |name: &str| {
        granted[name]
            .as_bool()
            .ok_or_else(|| format!("{} answered no {name} permission: {granted}", app.display()))
    };
    Ok(Permissions {
        accessibility: flag("accessibility")?,
        screen_recording: flag("screen_recording")?,
    })
}

pub async fn relay(app: &Path) -> Result<(), String> {
    let (mut reader, mut writer) = crate::bundle::launch(app).await?.into_split();
    let (mut stdin, mut stdout) = (
        nanocode_executor::fs::stdin(),
        nanocode_executor::fs::stdout(),
    );
    let (sent, received) = nanocode_sync::join!(
        async {
            let sent = nanocode_io::copy(&mut stdin, &mut writer).await;
            let _ = writer.shutdown().await;
            sent
        },
        nanocode_io::copy(&mut reader, &mut stdout)
    );
    sent.and(received)
        .map(|_| ())
        .map_err(|e| format!("relay to {} stopped: {e}", app.display()))
}

#[derive(Clone)]
pub struct SessionConfig {
    pub mode: DesktopMode,
    pub policy: Option<Policy>,
    pub lease_idle: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            mode: DesktopMode::Interactive,
            policy: None,
            lease_idle: Duration::from_secs(180),
        }
    }
}

pub struct DesktopSession {
    capture: CaptureHub,
    gate: Arc<ControlGate>,
    hud: Arc<LiveHud>,
    leases: Arc<Atom<Leases>>,
    mode: Arc<Atom<DesktopMode>>,
    policy: Option<Policy>,
    cache: TargetCache,
    ax_diff: crate::ax_diff::AxDiffEngine,
    fences: HashMap<i64, ActionFence>,
    next_fence: u64,
}

impl Drop for DesktopSession {
    fn drop(&mut self) {
        self.capture.evict_all();
        macos::flush_pending_clipboard_restore();
    }
}

impl DesktopSession {
    #[must_use]
    pub fn new(gate: Arc<ControlGate>) -> Self {
        Self::with_config(
            gate,
            Arc::new(LiveHud::new()),
            Arc::new(Atom::new(Leases::new(Duration::from_secs(180)))),
            SessionConfig::default(),
        )
    }

    #[must_use]
    pub fn with_config(
        gate: Arc<ControlGate>,
        hud: Arc<LiveHud>,
        leases: Arc<Atom<Leases>>,
        config: SessionConfig,
    ) -> Self {
        Self::with_shared_mode(
            gate,
            hud,
            leases,
            Arc::new(Atom::new(config.mode)),
            config.policy,
        )
    }

    #[must_use]
    pub fn with_shared_mode(
        gate: Arc<ControlGate>,
        hud: Arc<LiveHud>,
        leases: Arc<Atom<Leases>>,
        mode: Arc<Atom<DesktopMode>>,
        policy: Option<Policy>,
    ) -> Self {
        Self {
            capture: CaptureHub::new(),
            gate,
            hud,
            leases,
            mode,
            policy,
            cache: TargetCache::new(),
            ax_diff: crate::ax_diff::AxDiffEngine::new(),
            fences: HashMap::new(),
            next_fence: 0,
        }
    }

    pub fn call(&mut self, name: &str, args: &Value) -> Result<Value, String> {
        let mode = self.mode.read(|m| *m);
        if !mode.permits(name) {
            return Err(format!(
                "Action {name} is blocked in {} mode, so nothing ran.",
                mode.as_str()
            ));
        }
        self.capture.evict_idle(Duration::from_secs(10));
        let now_ms = self.capture.now_ms();
        check_deadline(now_ms, args["deadline_ms"].as_u64())?;
        if matches!(
            name,
            "click"
                | "drag"
                | "press_key"
                | "type_text"
                | "paste"
                | "scroll"
                | "set_value"
                | "select_text"
                | "perform_secondary_action"
                | "run_steps"
        ) && macos::escape_pressed()
        {
            self.capture.evict_all();
            self.gate.interrupt(InterruptReason::UserEscape);
            self.hud
                .record_interrupt(InterruptReason::UserEscape, now_ms);
            return Err(
                "Execution was interrupted (user_escape); call resume before continuing.".into(),
            );
        }
        match name {
            "list_apps" => Ok(self.list_apps(args)),
            "launch_app" => self.launch(args),
            "list_windows" => self.windows(args),
            "observe" => self.observe(args),
            "click" => self.click(args),
            "drag" => self.drag(args),
            "press_key" => self.press_key(args),
            "type_text" => {
                self.text_action("type_text", args, |pid, t| Ok(macos::type_keys(pid, t)))
            }
            "paste" => self.text_action("paste", args, macos::paste),
            "scroll" => self.scroll(args),
            "set_value" => {
                self.ax_action("set_value", args, "value", false, macos::set_value_by_index)
            }
            "select_text" => self.ax_action(
                "select_text",
                args,
                "text",
                false,
                macos::select_text_by_index,
            ),
            "perform_secondary_action" => self.ax_action(
                "perform_secondary_action",
                args,
                "action",
                true,
                macos::perform_secondary_action_by_index,
            ),
            "run_steps" => self.run_steps(args),
            "screen_annotate" => self.screen_annotate(args, now_ms),
            "stream_status" => self.stream_status(args),
            "interrupt" => {
                let reason = InterruptReason::parse_or(
                    args["reason"].as_str(),
                    InterruptReason::CallerCancelled,
                );
                self.capture.evict_all();
                self.gate.interrupt(reason);
                self.hud.record_interrupt(reason, now_ms);
                Ok(done(
                    format!("Interrupted ({}).", reason.name()),
                    json!({"interrupted": true, "reason": reason.name()}),
                ))
            }
            "resume" => {
                self.gate.clear_interrupt();
                self.hud.clear_interrupt(now_ms);
                Ok(done("Resumed.", json!({"interrupted": false})))
            }
            "turn_ended" => {
                let session_id = args["session_id"].as_str().unwrap_or_default();
                let turn_id = args["turn_id"].as_str().unwrap_or_default();
                self.capture.evict_all();
                self.leases.update(|leases| leases.end(session_id, turn_id));
                self.hud.end_turn(session_id, now_ms);
                Ok(done(
                    "Released desktop lease.",
                    json!({"released": true, "session_id": session_id, "turn_id": turn_id}),
                ))
            }
            "clipboard_read" => {
                let text = macos::clipboard_read()?;
                Ok(done(text.clone(), json!({"text": text})))
            }
            "clipboard_write" => {
                let text = args["text"]
                    .as_str()
                    .ok_or("clipboard_write needs text, so nothing ran.")?;
                macos::clipboard_write_text(text)?;
                Ok(done("Updated clipboard.", json!({})))
            }
            other => Err(format!("Unknown desktop action {other:?}, so nothing ran.")),
        }
    }

    fn check_not_interrupted(&self) -> Result<(), String> {
        if let Some(reason) = self.gate.interrupted() {
            return Err(format!(
                "Execution was interrupted ({}); call resume before continuing.",
                reason.name()
            ));
        }
        Ok(())
    }

    fn check_app_access(&self, app: &App, args: &Value) -> Result<(), String> {
        self.gate.check_policy(&app.name, &app.id)?;
        if let Some(policy) = &self.policy {
            policy(AppIdentity {
                name: &app.name,
                id: &app.id,
            })?;
        }
        if let Some(session_id) = args["session_id"].as_str().filter(|s| !s.is_empty()) {
            let turn_id = args["turn_id"].as_str().unwrap_or("default");
            let key = if app.id.is_empty() {
                &app.name
            } else {
                &app.id
            };
            if !self
                .leases
                .update(|l| l.take(key, session_id, turn_id, Instant::now()))
            {
                return Err(format!(
                    "Another thread currently owns {}, so nothing ran.",
                    app.name
                ));
            }
        }
        Ok(())
    }

    fn app(&mut self, args: &Value) -> Result<App, String> {
        let pid = args["pid"]
            .as_i64()
            .ok_or("pid is required, so nothing ran.")?;
        self.cache
            .resolve_app(pid, macos::pid_alive, macos::running_app)
    }

    fn resolve_live_window(
        &mut self,
        app: &App,
        require_focus: bool,
        args: &Value,
    ) -> Result<Option<CachedWindow>, String> {
        self.check_not_interrupted()?;
        self.check_app_access(app, args)?;
        let mut snapshot = macos::window_snapshot(app.pid);
        if require_focus
            && args["auto_focus"] == true
            && snapshot.frontmost.is_none_or(|(pid, _)| pid != app.pid)
        {
            macos::focus_app(app.pid);
            for _ in 0..6 {
                std::thread::sleep(Duration::from_millis(10));
                snapshot = macos::window_snapshot(app.pid);
                if snapshot.frontmost.is_some_and(|(pid, _)| pid == app.pid) {
                    break;
                }
            }
        }
        let focus_epoch = self.gate.set_focus(
            snapshot
                .frontmost
                .map(|(pid, window_id)| FocusTarget { pid, window_id }),
        );
        let prev_id = self.fences.get(&app.pid).map(|f| f.window_id);
        let Some(update) = self
            .cache
            .resolve_window(app.pid, snapshot.target, focus_epoch)
        else {
            if let Some(id) = prev_id {
                self.capture.evict(id);
            }
            if require_focus {
                return Err(format!(
                    "{} has no visible window on screen, so nothing ran.",
                    app.name
                ));
            }
            return Ok(None);
        };
        if update.window_changed
            && let Some(id) = prev_id
            && id != update.window.window_id
        {
            self.capture.evict(id);
        }
        if require_focus {
            self.gate.check_focus(FocusTarget {
                pid: app.pid,
                window_id: update.window.window_id,
            })?;
        }
        Ok(Some(update.window))
    }

    fn record_fence(&mut self, pid: i64, cached: CachedWindow) {
        self.next_fence += 1;
        let fence = self.capture.fence(
            cached.window_id,
            Some((cached.width_px, cached.height_px)),
            self.next_fence,
            MAX_SCREENSHOT_B64,
        );
        self.fences.insert(pid, fence);
    }

    fn record_hud_step(
        &self,
        action: &str,
        app: &App,
        cached: CachedWindow,
        cursor: Option<(f64, f64)>,
        args: &Value,
    ) {
        let summary = step_line(action, &app.name, args);
        self.hud.record_step(&LiveStep {
            session_id: args["session_id"].as_str().unwrap_or_default(),
            pid: Some(app.pid),
            window_id: Some(cached.window_id),
            app_name: &app.name,
            bundle_id: &app.id,
            step_summary: &summary,
            cursor,
            updated_ms: self.capture.now_ms(),
        });
    }

    fn finish_action(
        &mut self,
        action: &str,
        message: String,
        app: &App,
        cached: CachedWindow,
        cursor: Option<(f64, f64)>,
        args: &Value,
    ) -> Result<Value, String> {
        self.record_hud_step(action, app, cached, cursor, args);
        if args["include_screenshot"] != true {
            return Ok(done(message, json!({})));
        }
        let wait_ms = match args["wait_for_change_ms"].as_u64() {
            Some(ms) => validate_wait_budget_ms(ms)?,
            None => crate::stream::settle_budget_for_action(action),
        };
        let fence = self.fences.remove(&app.pid);
        let (mut structured, mut text, mut content) = (Map::new(), vec![message], Vec::new());
        self.attach_capture(
            cached,
            fence,
            wait_ms,
            &mut structured,
            &mut text,
            &mut content,
        );
        content.insert(0, json!({"type": "text", "text": text.join("\n")}));
        Ok(json!({"content": content, "structuredContent": Value::Object(structured)}))
    }

    fn attach_capture(
        &mut self,
        cached: CachedWindow,
        fence: Option<ActionFence>,
        wait_ms: u64,
        structured: &mut Map<String, Value>,
        text: &mut Vec<String>,
        content: &mut Vec<Value>,
    ) {
        let req = CaptureRequest {
            window_id: cached.window_id,
            size: Some((cached.width_px, cached.height_px)),
            fence,
            wait_ms,
            max_bytes: MAX_SCREENSHOT_B64,
        };
        match self.capture.capture_fresh(req, &self.gate) {
            Ok(freshness) => attach_freshness(freshness, &self.hud, structured, text, content),
            Err(why) => text.push(format!("(no screenshot: {why})")),
        }
    }

    fn list_apps(&mut self, args: &Value) -> Value {
        let best_effort = args["best_effort"] == true;
        let running = macos::apps();
        self.cache.seed_apps(&running);
        let mut apps: Vec<Value> = running
            .iter()
            .filter(|a| a.windows || best_effort)
            .map(|a| record(a, true))
            .collect();
        if best_effort {
            let paths: Vec<&str> = running.iter().map(|a| a.path.as_str()).collect();
            for app in macos::catalog() {
                if !app.background && !paths.contains(&app.path.as_str()) {
                    apps.push(record(&app, false));
                }
            }
        }
        let text = apps
            .iter()
            .map(|a| {
                format!(
                    "{}{}",
                    a["name"].as_str().unwrap_or_default(),
                    if a["running"] == true {
                        " (running)"
                    } else {
                        ""
                    }
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        done(text, json!({"apps": apps}))
    }

    fn launch(&mut self, args: &Value) -> Result<Value, String> {
        let wanted = ["bundle_id", "launch_path", "name"]
            .into_iter()
            .find_map(|k| args[k].as_str().filter(|v| !v.trim().is_empty()))
            .ok_or("launch_app needs bundle_id, launch_path or name, so nothing ran.")?;
        let app = macos::launch_app(wanted)?;
        self.cache.record_app(app.clone());
        Ok(done(
            format!("{} runs with pid {}.", app.name, app.pid),
            json!({"pid": app.pid, "name": app.name, "bundle_id": app.id}),
        ))
    }

    fn windows(&mut self, args: &Value) -> Result<Value, String> {
        macos::ready()?;
        let list = macos::list_windows(args["pid"].as_i64());
        let windows: Vec<Value> = list
            .iter()
            .map(|w| {
                json!({
                    "window_id": w.window_id, "pid": w.pid, "app_name": w.owner_name,
                    "title": w.title,
                    "frame": {"x": w.frame.0, "y": w.frame.1, "width": w.frame.2, "height": w.frame.3},
                    "is_on_screen": true,
                })
            })
            .collect();
        let text = list
            .iter()
            .map(|w| {
                format!(
                    "{} {} (pid {}) {} ({:.0}x{:.0})",
                    w.window_id, w.owner_name, w.pid, w.title, w.frame.2, w.frame.3
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        Ok(done(text, json!({"windows": windows})))
    }

    fn observe(&mut self, args: &Value) -> Result<Value, String> {
        macos::ready()?;
        let app = self.app(args)?;
        let cached = self
            .resolve_live_window(&app, false, args)?
            .ok_or_else(|| format!("{} has no visible window on screen", app.name))?;
        self.record_hud_step("observe", &app, cached, None, args);
        let wait_ms = args["wait_for_change_ms"]
            .as_u64()
            .map(validate_wait_budget_ms)
            .transpose()?
            .unwrap_or(0);
        let explicit_seq = args["after_frame_seq"].as_u64();
        let explicit_hash = args["after_frame_hash"].as_u64().or_else(|| {
            args["after_frame_hash"]
                .as_str()
                .and_then(|hex| u64::from_str_radix(hex, 16).ok())
        });
        let fence = self.fences.remove(&app.pid).or_else(|| {
            (explicit_seq.is_some() || explicit_hash.is_some()).then(|| ActionFence {
                id: 0,
                window_id: cached.window_id,
                dispatched_at_ms: self.capture.now_ms(),
                baseline_seq: explicit_seq.unwrap_or(0),
                baseline_hash: explicit_hash.unwrap_or(0),
                ax_epoch: 0,
            })
        });
        let mut structured = Map::from_iter([
            ("pid".into(), app.pid.into()),
            ("window_id".into(), cached.window_id.into()),
            ("width".into(), cached.width_px.into()),
            ("height".into(), cached.height_px.into()),
        ]);
        let (mut text, mut content) = (Vec::new(), Vec::new());
        if args["include_screenshot"] != false {
            self.attach_capture(
                cached,
                fence,
                wait_ms,
                &mut structured,
                &mut text,
                &mut content,
            );
        }
        if args["include_ax"] == true || args["include_accessibility_tree"] == true {
            let disable_diff = args["disable_diff"] == true || args["disableDiff"] == true;
            let nodes = macos::capture_ax_nodes(app.pid)
                .into_iter()
                .map(|(n, _)| n)
                .collect();
            let diff = self.ax_diff.update(app.pid, nodes, disable_diff);
            structured.insert("ax_summary".into(), diff.text.clone().into());
            structured.insert("ax_is_diff".into(), diff.is_diff.into());
            structured.insert("ax_changed".into(), diff.changed.into());
            structured.insert("ax_node_count".into(), diff.node_count.into());
            text.push(diff.text);
        }
        content.insert(0, json!({"type": "text", "text": text.join("\n")}));
        Ok(json!({"content": content, "structuredContent": Value::Object(structured)}))
    }

    fn click(&mut self, args: &Value) -> Result<Value, String> {
        macos::ready()?;
        let app = self.app(args)?;
        let button = match args["button"].as_str().unwrap_or("left") {
            "right" => Button::Right,
            "middle" => Button::Middle,
            _ => Button::Left,
        };
        let count = u32::try_from(args["count"].as_u64().unwrap_or(1))
            .map_err(|_| "invalid click count, so nothing ran.")?;
        let modifiers = parse_modifiers(args)?;
        let duration = parse_duration_ms(args)?;
        let cached = self
            .resolve_live_window(&app, true, args)?
            .ok_or(NO_WINDOW_PLACE)?;
        if let Some(idx) = args["element_index"]
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
        {
            self.record_fence(app.pid, cached);
            let (msg, cursor) =
                macos::click_ax_element(app.pid, &cached, idx, button, count, modifiers, duration)?;
            return self.finish_action("click", msg, &app, cached, cursor, args);
        }
        let (Some(x), Some(y)) = (args["x"].as_f64(), args["y"].as_f64()) else {
            return Err("click needs element_index or x and y coordinates, so nothing ran.".into());
        };
        self.record_fence(app.pid, cached);
        let msg =
            macos::click_at_frame(app.pid, &cached, (x, y), button, count, modifiers, duration);
        self.finish_action("click", msg, &app, cached, Some((x, y)), args)
    }

    fn ax_action(
        &mut self,
        name: &str,
        args: &Value,
        val_key: &str,
        non_empty: bool,
        run: impl FnOnce(i64, usize, &str) -> Result<String, String>,
    ) -> Result<Value, String> {
        macos::ready()?;
        let app = self.app(args)?;
        let index = args["element_index"]
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .ok_or_else(|| format!("{name} needs element_index, so nothing ran."))?;
        let val = args[val_key]
            .as_str()
            .filter(|v| !non_empty || !v.trim().is_empty())
            .ok_or_else(|| format!("{name} needs {val_key}, so nothing ran."))?;
        let cached = self
            .resolve_live_window(&app, true, args)?
            .ok_or(NO_WINDOW_PLACE)?;
        self.record_fence(app.pid, cached);
        let msg = run(app.pid, index, val)?;
        self.finish_action(name, msg, &app, cached, None, args)
    }

    fn text_action(
        &mut self,
        name: &str,
        args: &Value,
        run: impl FnOnce(i64, &str) -> Result<String, String>,
    ) -> Result<Value, String> {
        macos::ready()?;
        let app = self.app(args)?;
        let text = args["text"]
            .as_str()
            .ok_or_else(|| format!("{name} needs text, so nothing ran."))?;
        let cached = self
            .resolve_live_window(&app, true, args)?
            .ok_or(NO_WINDOW_PLACE)?;
        self.record_fence(app.pid, cached);
        let msg = run(app.pid, text)?;
        self.finish_action(name, msg, &app, cached, None, args)
    }

    fn drag(&mut self, args: &Value) -> Result<Value, String> {
        macos::ready()?;
        let app = self.app(args)?;
        let (Some(fx), Some(fy), Some(tx), Some(ty)) = (
            args["from_x"].as_f64(),
            args["from_y"].as_f64(),
            args["to_x"].as_f64(),
            args["to_y"].as_f64(),
        ) else {
            return Err("drag needs from_x, from_y, to_x, to_y, so nothing ran.".into());
        };
        let cached = self
            .resolve_live_window(&app, true, args)?
            .ok_or(NO_WINDOW_PLACE)?;
        self.record_fence(app.pid, cached);
        let msg = macos::drag_at_frame(app.pid, &cached, (fx, fy), (tx, ty));
        self.finish_action("drag", msg, &app, cached, Some((tx, ty)), args)
    }

    fn scroll(&mut self, args: &Value) -> Result<Value, String> {
        macos::ready()?;
        let app = self.app(args)?;
        let direction = args["direction"]
            .as_str()
            .and_then(Direction::parse)
            .ok_or("scroll needs direction up|down|left|right, so nothing ran.")?;
        let cached = self
            .resolve_live_window(
                &app,
                self.mode.read(|m| *m) == DesktopMode::Interactive,
                args,
            )?
            .ok_or(NO_WINDOW_PLACE)?;
        let (x, y) = (
            args["x"].as_f64().unwrap_or(cached.frame.2 / 2.0),
            args["y"].as_f64().unwrap_or(cached.frame.3 / 2.0),
        );
        let amount = args["amount"].as_f64().unwrap_or(240.0);
        let pixels = if args["by"] == "page" {
            let span = match direction {
                Direction::Up | Direction::Down => cached.frame.3,
                Direction::Left | Direction::Right => cached.frame.2,
            };
            (amount * span * 0.8).max(1.0)
        } else {
            amount
        };
        self.record_fence(app.pid, cached);
        let msg = macos::scroll_at_frame(app.pid, &cached, (x, y), direction, pixels);
        self.finish_action("scroll", msg, &app, cached, Some((x, y)), args)
    }

    fn press_key(&mut self, args: &Value) -> Result<Value, String> {
        macos::ready()?;
        let app = self.app(args)?;
        let key = args["key"]
            .as_str()
            .filter(|k| !k.trim().is_empty())
            .ok_or("press_key needs key, so nothing ran.")?;
        let duration = parse_duration_ms(args)?;
        let mut parts: Vec<&str> = args["modifiers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        parts.push(key);
        let chord = Chord::parse(&parts.join("+"))?;
        let cached = self
            .resolve_live_window(&app, true, args)?
            .ok_or(NO_WINDOW_PLACE)?;
        self.record_fence(app.pid, cached);
        let msg = macos::press_key(app.pid, &chord, duration)?;
        self.finish_action("press_key", msg, &app, cached, None, args)
    }

    fn run_steps(&mut self, args: &Value) -> Result<Value, String> {
        self.check_not_interrupted()?;
        let steps = args["steps"]
            .as_array()
            .ok_or("run_steps needs a steps array, so nothing ran.")?;
        if steps.is_empty() {
            return Ok(done(
                "No steps to run.",
                json!({"completed": 0, "skipped": 0, "results": []}),
            ));
        }
        if steps.len() > BATCH_STEPS_MAX {
            return Err(format!(
                "run_steps accepts at most {BATCH_STEPS_MAX} steps per batch, so nothing ran."
            ));
        }
        let (mut completed, mut interrupted, mut last_result) = (0usize, None, None);
        let mut results = Vec::with_capacity(steps.len());
        let total = steps.len();
        for (index, step) in steps.iter().enumerate() {
            if macos::escape_pressed() {
                self.gate.interrupt(InterruptReason::UserEscape);
                self.hud
                    .record_interrupt(InterruptReason::UserEscape, self.capture.now_ms());
            }
            if let Some(reason) = self.gate.interrupted() {
                interrupted = Some(reason.name().to_owned());
                break;
            }
            let tool = step["tool"]
                .as_str()
                .ok_or_else(|| format!("step {index} missing tool, so batch stopped."))?;
            let mut step_args = step["args"].as_object().cloned().unwrap_or_default();
            for key in ["pid", "deadline_ms", "session_id", "turn_id"] {
                if !args[key].is_null() && !step_args.contains_key(key) {
                    step_args.insert(key.into(), args[key].clone());
                }
            }
            if args["auto_focus"] == true && !step_args.contains_key("auto_focus") {
                step_args.insert("auto_focus".into(), true.into());
            }
            step_args
                .entry("include_screenshot".to_owned())
                .or_insert_with(|| {
                    (index + 1 == total && args["include_screenshot"] != false).into()
                });
            match self.call(tool, &Value::Object(step_args)) {
                Ok(res) => {
                    completed += 1;
                    results.push(json!({"index": index, "tool": tool, "status": "ok"}));
                    last_result = Some(res);
                }
                Err(error) => {
                    return Err(format!(
                        "Batch stopped at step {index} ({tool}) after {completed} completed: {error}"
                    ));
                }
            }
        }
        let mut structured = Map::from_iter([
            ("completed".into(), completed.into()),
            ("skipped".into(), total.saturating_sub(completed).into()),
            ("interrupted".into(), json!(interrupted)),
            ("results".into(), Value::Array(results)),
        ]);
        let mut content = vec![
            json!({"type": "text", "text": format!("Completed {completed} of {total} steps.")}),
        ];
        if let Some(last) = last_result {
            if let Some(sc) = last["structuredContent"].as_object() {
                for key in [
                    "capture_source",
                    "frame_seq",
                    "frame_at_ms",
                    "frame_hash",
                    "frame_fresh",
                    "frame_changed",
                    "action_to_frame_ms",
                    "width",
                    "height",
                ] {
                    if let Some(val) = sc.get(key) {
                        structured.insert(key.into(), val.clone());
                    }
                }
            }
            if let Some(parts) = last["content"].as_array() {
                content.extend(parts.iter().filter(|p| p["type"] == "image").cloned());
            }
        }
        Ok(
            json!({"content": content, "structuredContent": Value::Object(structured), "isError": false}),
        )
    }

    fn screen_annotate(&mut self, args: &Value, now_ms: u64) -> Result<Value, String> {
        let op = args["op"].as_str().unwrap_or("upsert");
        if let Some(label) = args["pill_label"].as_str().filter(|s| !s.trim().is_empty()) {
            self.hud.set_pill_label(label, now_ms);
        }
        match op {
            "set_status" => {
                let label = args["text"]
                    .as_str()
                    .or_else(|| args["pill_label"].as_str())
                    .unwrap_or("Working");
                self.hud.set_pill_label(label, now_ms);
                Ok(done(
                    format!("Updated HUD pill to {label}."),
                    json!({"op": "set_status", "pill_label": label}),
                ))
            }
            "clear" => {
                self.hud.clear_annotations(now_ms);
                Ok(done(
                    "Cleared on-screen annotations.",
                    json!({"op": "clear"}),
                ))
            }
            "remove" => {
                let id = args["id"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or("screen_annotate remove needs id, so nothing ran.")?;
                self.hud.remove_annotation(id, now_ms);
                Ok(done(
                    format!("Removed annotation {id}."),
                    json!({"op": "remove", "id": id}),
                ))
            }
            "ink" => {
                let script = if let Some(s) = args["commands"].as_str() {
                    s.to_owned()
                } else if let Some(arr) = args["commands"].as_array() {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    return Err("screen_annotate ink needs commands, so nothing ran.".into());
                };
                let actions = parse_ink_commands(&script);
                let applied = actions.len();
                for action in actions {
                    match action {
                        InkAction::Upsert(ann) => self.hud.upsert_annotation(ann, now_ms),
                        InkAction::Erase(id) => self.hud.remove_annotation(&id, now_ms),
                        InkAction::Clear => self.hud.clear_annotations(now_ms),
                    }
                }
                Ok(done(
                    format!("Applied {applied} ink commands."),
                    json!({"op": "ink", "applied": applied}),
                ))
            }
            "upsert" => {
                let opt_f = |k: &str, lo: f64, hi: f64| {
                    args[k]
                        .as_f64()
                        .filter(|v| v.is_finite())
                        .map(|v| v.clamp(lo, hi))
                };
                let opt_s = |k: &str| args[k].as_str().map(str::to_owned);
                let id = args["id"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("primary")
                    .to_owned();
                let items = args["items"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|item| {
                                let label = item["text"].as_str()?.trim();
                                (!label.is_empty()).then(|| ChecklistItem {
                                    text: label.to_owned(),
                                    done: item["done"].as_bool().unwrap_or(false),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let points = args["points"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|pt| {
                                let pair = pt.as_array()?;
                                let px = pair.first()?.as_f64().filter(|v| v.is_finite())?;
                                let py = pair.get(1)?.as_f64().filter(|v| v.is_finite())?;
                                Some((px.clamp(0.0, 1.0), py.clamp(0.0, 1.0)))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                self.hud.upsert_annotation(
                    ScreenAnnotation {
                        id: id.clone(),
                        kind: args["kind"].as_str().unwrap_or("text").to_owned(),
                        x: opt_f("x", 0.0, 1.0).unwrap_or(0.08),
                        y: opt_f("y", 0.0, 1.0).unwrap_or(0.22),
                        width: opt_f("width", 0.01, 1.0),
                        height: opt_f("height", 0.01, 1.0),
                        text: opt_s("text"),
                        items,
                        tone: opt_s("tone"),
                        size: opt_s("size"),
                        x2: opt_f("x2", 0.0, 1.0),
                        y2: opt_f("y2", 0.0, 1.0),
                        radius: opt_f("radius", 0.0, 512.0),
                        stroke_width: opt_f("stroke_width", 0.5, 64.0),
                        fill: opt_s("fill"),
                        color: opt_s("color"),
                        symbol: opt_s("symbol"),
                        points,
                    },
                    now_ms,
                );
                Ok(done(
                    format!("Updated on-screen annotation {id}."),
                    json!({"op": "upsert", "id": id}),
                ))
            }
            other => Err(format!(
                "Unsupported screen_annotate op {other:?}, so nothing ran."
            )),
        }
    }

    fn stream_status(&mut self, args: &Value) -> Result<Value, String> {
        let cache = self.cache.stats();
        let mut payload = json!({
            "active": false,
            "mode": self.mode.read(|m| m.as_str()),
            "interrupted": self.gate.interrupted().map(InterruptReason::name),
            "hud": self.hud.snapshot().meta_json(),
            "cache": {
                "app_hits": cache.app_hits, "app_misses": cache.app_misses,
                "dead_pid_evictions": cache.dead_pid_evictions, "window_hits": cache.window_hits,
                "window_changes": cache.window_changes, "window_resizes": cache.window_resizes,
                "window_evictions": cache.window_evictions,
            },
            "profile": {"target_fps": TURBO_CAPTURE_FPS, "wait_budget_ms": TURBO_WAIT_BUDGET_MS},
        });
        let window_id = args["window_id"]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .or_else(|| {
                macos::window_snapshot(args["pid"].as_i64()?)
                    .target
                    .map(|(id, _)| id)
            });
        let Some(window_id) = window_id else {
            return Ok(done("No active capture stream.", payload));
        };
        let obj = payload.as_object_mut().expect("json object");
        obj.insert("window_id".into(), window_id.into());
        let Some((source, stats, live)) = self.capture.status(window_id) else {
            return Ok(done(
                format!("No stream started for window {window_id}."),
                payload,
            ));
        };
        obj.insert("active".into(), true.into());
        obj.insert("capture_source".into(), source.name().into());
        obj.insert("live".into(), live.into());
        obj.insert("received".into(), stats.received.into());
        obj.insert("accepted".into(), stats.accepted.into());
        obj.insert("stale_rejected".into(), stats.stale_rejected.into());
        obj.insert("reordered_rejected".into(), stats.reordered_rejected.into());
        obj.insert("dropped".into(), stats.dropped.into());
        Ok(done(
            format!(
                "Stream {window_id} ({}, {} frames).",
                source.name(),
                stats.accepted
            ),
            payload,
        ))
    }
}

pub struct Server {
    session: Arc<Worker<DesktopSession>>,
    gate: Arc<ControlGate>,
    hud: Arc<LiveHud>,
    leases: Arc<Atom<Leases>>,
    mode: Arc<Atom<DesktopMode>>,
    tools: Value,
}

impl Server {
    pub async fn start(label: &str) -> Result<Self, String> {
        Self::start_with(label, SessionConfig::default()).await
    }

    pub async fn start_with(_label: &str, config: SessionConfig) -> Result<Self, String> {
        let gate = Arc::new(ControlGate::new());
        let hud = Arc::new(LiveHud::new());
        let leases = Arc::new(Atom::new(Leases::new(config.lease_idle)));
        let mode = Arc::new(Atom::new(config.mode));
        let session = DesktopSession::with_shared_mode(
            Arc::clone(&gate),
            Arc::clone(&hud),
            Arc::clone(&leases),
            Arc::clone(&mode),
            config.policy,
        );
        Ok(Self {
            session: Arc::new(Worker::spawn(SHIM_THREAD, session).map_err(|e| e.to_string())?),
            gate,
            hud,
            leases,
            mode,
            tools: tools(),
        })
    }

    #[must_use]
    pub fn mode(&self) -> DesktopMode {
        self.mode.read(|m| *m)
    }

    pub fn set_mode(&self, mode: DesktopMode) {
        self.mode.update(|current| *current = mode);
    }

    pub async fn shutdown(&self) {
        if let Ok(finished) = self
            .session
            .run(Some(Duration::from_secs(2)), |_| {
                macos::flush_pending_clipboard_restore()
            })
            .await
        {
            let _ = finished.await;
        }
    }

    pub const fn tools(&self) -> &Value {
        &self.tools
    }

    #[must_use]
    pub fn live_snapshot(&self) -> LiveSnapshot {
        self.hud.snapshot()
    }

    pub fn end_turn(&self, session_id: &str, turn_id: &str) {
        let empty = self.leases.update(|l| {
            l.end(session_id, turn_id);
            l.is_empty()
        });
        if empty {
            self.hud.end_turn(session_id, 0);
        }
    }

    pub fn interrupt_now(&self, reason: InterruptReason) {
        self.gate.interrupt(reason);
        self.hud.record_interrupt(reason, 0);
    }

    pub async fn request(&self, message: Value) -> Option<Value> {
        let method = message["method"].as_str();
        let id = message.get("id").cloned();
        let result = match (method, &id) {
            (Some(_), None) => return None,
            (None, _) => Err((INVALID_REQUEST, "Invalid Request: no method".to_owned())),
            (Some("initialize"), Some(_)) => Ok(json!({
                "protocolVersion": message["params"]["protocolVersion"].as_str().unwrap_or(PROTOCOL_VERSION),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "nanocode-cua-driver", "version": env!("CARGO_PKG_VERSION")},
            })),
            (Some("ping"), Some(_)) => Ok(json!({})),
            (Some("nanocode/permissions"), Some(_)) => {
                let g = if message["params"]["request"] == true {
                    request_permissions()
                } else {
                    permissions()
                };
                Ok(
                    json!({"accessibility": g.accessibility, "screen_recording": g.screen_recording}),
                )
            }
            (Some("tools/list"), Some(_)) => Ok(self.tools.clone()),
            (Some("tools/call"), Some(_)) => self
                .call_tool(
                    message["params"]["name"].as_str().unwrap_or_default(),
                    message["params"]["arguments"].clone(),
                )
                .await
                .map_err(|e| (e.code, e.message)),
            (Some(other), Some(_)) => Err((METHOD_NOT_FOUND, format!("Method not found: {other}"))),
        };
        let id = id.unwrap_or(Value::Null);
        Some(match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, message)) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
            }
        })
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, RpcError> {
        if name == "interrupt" {
            let reason = InterruptReason::parse_or(
                arguments["reason"].as_str(),
                InterruptReason::CallerCancelled,
            );
            self.gate.interrupt(reason);
            return Ok(done(
                format!("Interrupted ({}).", reason.name()),
                json!({"interrupted": true, "reason": reason.name()}),
            ));
        }
        if name == "resume" {
            self.gate.clear_interrupt();
            return Ok(done("Resumed.", json!({"interrupted": false})));
        }
        let name = name.to_owned();
        let called = self
            .session
            .run(None, move |session| session.call(&name, &arguments))
            .await
            .map_err(|()| RpcError::new(INTERNAL_ERROR, STOPPED))?;
        match called.await {
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err(message))) => {
                Ok(json!({"content": [{"type": "text", "text": message}], "isError": true}))
            }
            Ok(Err(_)) | Err(_) => Err(RpcError::new(INTERNAL_ERROR, STOPPED)),
        }
    }
}

pub async fn serve_stdio() -> Result<(), String> {
    let server = Server::start("stdio").await?;
    serve(
        &server,
        nanocode_executor::fs::stdin(),
        nanocode_executor::fs::stdout(),
    )
    .await
}

pub async fn serve_socket(socket: &Path) -> Result<(), String> {
    let _ = std::fs::remove_file(socket);
    let listener = nanocode_executor::net::UnixListener::bind(socket)
        .map_err(|e| format!("bind {} failed: {e}", socket.display()))?;
    let server = Server::start("socket").await?;
    let (stream, _) = listener
        .accept()
        .await
        .map_err(|e| format!("accept {} failed: {e}", socket.display()))?;
    let (reader, writer) = stream.into_split();
    serve(&server, reader, writer).await
}

async fn serve<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    server: &Server,
    reader: R,
    mut writer: W,
) -> Result<(), String> {
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|e| format!("read error: {e}"))?
    {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(message) => server.request(message).await,
            Err(error) => Some(json!({
                "jsonrpc": "2.0", "id": Value::Null,
                "error": {"code": PARSE_ERROR, "message": format!("Parse error: {error}")},
            })),
        };
        if let Some(reply) = reply {
            let mut out = serde_json::to_string(&reply).map_err(|e| e.to_string())?;
            out.push('\n');
            writer
                .write_all(out.as_bytes())
                .await
                .map_err(|e| format!("write error: {e}"))?;
            writer
                .flush()
                .await
                .map_err(|e| format!("flush error: {e}"))?;
        }
    }
    Ok(())
}

fn push_frame(
    frame: &Frame,
    hud: &LiveHud,
    structured: &mut Map<String, Value>,
    content: &mut Vec<Value>,
) {
    hud.record_frame(
        frame.seq,
        frame.width,
        frame.height,
        Arc::clone(&frame.jpeg),
        frame.captured_at_ms,
    );
    structured.insert("capture_source".into(), frame.source.name().into());
    structured.insert("frame_seq".into(), frame.seq.into());
    structured.insert("frame_at_ms".into(), frame.captured_at_ms.into());
    structured.insert(
        "frame_hash".into(),
        format!("{:016x}", frame.content_hash).into(),
    );
    content.push(
        json!({"type": "image", "mimeType": "image/jpeg", "data": STANDARD.encode(&frame.jpeg)}),
    );
}

fn attach_freshness(
    freshness: Freshness,
    hud: &LiveHud,
    structured: &mut Map<String, Value>,
    text: &mut Vec<String>,
    content: &mut Vec<Value>,
) {
    match freshness {
        Freshness::Changed {
            frame,
            via_ax,
            latency_ms,
        } => {
            push_frame(&frame, hud, structured, content);
            structured.insert("frame_fresh".into(), true.into());
            structured.insert("frame_changed".into(), true.into());
            structured.insert("action_to_frame_ms".into(), latency_ms.into());
            if via_ax {
                structured.insert("fresh_via_ax".into(), true.into());
            }
        }
        Freshness::Unchanged { frame, waited_ms } => {
            push_frame(&frame, hud, structured, content);
            structured.insert("frame_fresh".into(), true.into());
            structured.insert("frame_changed".into(), false.into());
            structured.insert("action_to_frame_ms".into(), waited_ms.into());
        }
        Freshness::StaleTimeout { latest, waited_ms } => {
            structured.insert("frame_fresh".into(), false.into());
            structured.insert("frame_changed".into(), false.into());
            structured.insert("action_to_frame_ms".into(), waited_ms.into());
            if let Some(frame) = latest {
                push_frame(&frame, hud, structured, content);
            }
        }
        Freshness::Interrupted(reason) => {
            structured.insert("frame_fresh".into(), false.into());
            structured.insert("interrupted".into(), reason.name().into());
            text.push(format!("(capture interrupted: {})", reason.name()));
        }
    }
}

fn done(text: impl Into<String>, structured: Value) -> Value {
    json!({"content": [{"type": "text", "text": text.into()}], "structuredContent": structured})
}

fn record(app: &App, running: bool) -> Value {
    let mut record = json!({"name": app.name, "launch_path": app.path, "running": running});
    if !app.id.is_empty() {
        record["bundle_id"] = app.id.clone().into();
    }
    if running {
        record["pid"] = app.pid.into();
    }
    record
}

fn parse_modifiers(args: &Value) -> Result<Modifiers, String> {
    let mut modifiers = Modifiers::default();
    if let Some(items) = args["modifiers"].as_array() {
        for item in items {
            let name = item
                .as_str()
                .ok_or("modifiers must be strings, so nothing ran.")?;
            modifiers.apply_name(name)?;
        }
    }
    Ok(modifiers)
}

fn parse_duration_ms(args: &Value) -> Result<Option<Duration>, String> {
    let Some(value) = args
        .get("duration_ms")
        .or_else(|| args.get("duration"))
        .filter(|v| !v.is_null())
    else {
        return Ok(None);
    };
    let ms = value
        .as_u64()
        .or_else(|| {
            value
                .as_f64()
                .filter(|n| n.is_finite() && *n >= 0.0)
                .map(|n| n.round() as u64)
        })
        .ok_or("duration_ms must be a non-negative number, so nothing ran.")?;
    validate_hold_duration_ms(ms).map(Some)
}

fn tools() -> Value {
    let obj = |properties: Value, required: &[&str]| json!({"type": "object", "properties": properties, "required": required});
    let fused = |mut properties: Value, required: &[&str]| {
        properties["include_screenshot"] = json!({"type": "boolean"});
        properties["wait_for_change_ms"] = json!({"type": "integer"});
        obj(properties, required)
    };
    let (integer, number, boolean, string) = (
        json!({"type": "integer"}),
        json!({"type": "number"}),
        json!({"type": "boolean"}),
        json!({"type": "string"}),
    );
    let modifiers = json!({"type": "array", "items": {"type": "string", "enum": ["cmd", "ctrl", "alt", "shift"]}});
    let direction = json!({"type": "string", "enum": ["up", "down", "left", "right"]});
    let tool = |name: &str, description: &str, input_schema: Value| json!({"name": name, "description": description, "inputSchema": input_schema});
    json!({"tools": [
        tool("list_apps", "List running apps with windows on screen (or installed catalog with best_effort).", obj(json!({"best_effort": boolean}), &[])),
        tool("launch_app", "Launch an app by bundle_id, launch_path, or name.", obj(json!({"bundle_id": string, "launch_path": string, "name": string}), &[])),
        tool("list_windows", "List visible on-screen windows via CoreGraphics.", obj(json!({"pid": integer}), &[])),
        tool("observe", "Capture a fresh 60fps ScreenCaptureKit JPEG frame and optional stateful AX diff.", obj(json!({"pid": integer, "include_screenshot": boolean, "include_ax": boolean, "disable_diff": boolean, "wait_for_change_ms": integer, "after_frame_seq": integer, "after_frame_hash": string}), &["pid"])),
        tool("click", "Click an AX element_index or screenshot coordinates with optional modifiers, hold duration, and fused fresh frame capture.", fused(json!({"pid": integer, "element_index": integer, "x": number, "y": number, "button": {"type": "string", "enum": ["left", "right", "middle"]}, "count": integer, "modifiers": modifiers, "duration_ms": number}), &["pid"])),
        tool("set_value", "Replace the value of an indexed editable AX element directly.", fused(json!({"pid": integer, "element_index": integer, "value": string}), &["pid", "element_index", "value"])),
        tool("select_text", "Select text within an indexed AX element.", fused(json!({"pid": integer, "element_index": integer, "text": string}), &["pid", "element_index", "text"])),
        tool("perform_secondary_action", "Invoke a named accessibility action on an indexed AX element.", fused(json!({"pid": integer, "element_index": integer, "action": string}), &["pid", "element_index", "action"])),
        tool("drag", "Drag between two screenshot coordinates with fused fresh frame capture.", fused(json!({"pid": integer, "from_x": number, "from_y": number, "to_x": number, "to_y": number}), &["pid", "from_x", "from_y", "to_x", "to_y"])),
        tool("press_key", "Press a key chord with optional hold duration and fused fresh frame capture.", fused(json!({"pid": integer, "key": string, "modifiers": modifiers, "duration_ms": number}), &["pid", "key"])),
        tool("type_text", "Type text into the focused window with fused fresh frame capture.", fused(json!({"pid": integer, "text": string}), &["pid", "text"])),
        tool("paste", "Write text to clipboard and paste via Cmd+V with fused fresh frame capture.", fused(json!({"pid": integer, "text": string}), &["pid", "text"])),
        tool("scroll", "Scroll window coordinates by pixels or pages with fused fresh frame capture.", fused(json!({"pid": integer, "x": number, "y": number, "direction": direction, "by": {"type": "string", "enum": ["page", "pixel"]}, "amount": number}), &["pid", "direction"])),
        tool("run_steps", "Execute a bounded local batch of desktop actions with per-step interrupt checks and no replay.", obj(json!({"pid": integer, "steps": {"type": "array", "items": {"type": "object", "properties": {"tool": string, "args": {"type": "object"}}, "required": ["tool"]}}}), &["steps"])),
        tool("screen_annotate", "Draw or update transparent click-through text, checklists, highlights, vector ink primitives, or status text directly on screen.", obj(json!({"op": {"type": "string", "enum": ["upsert", "remove", "clear", "set_status", "ink"]}, "commands": string, "id": string, "kind": {"type": "string", "enum": ["text", "checklist", "highlight", "badge", "platter", "line", "arrow", "polyline", "pen", "circle", "rect"]}, "x": number, "y": number, "x2": number, "y2": number, "width": number, "height": number, "radius": number, "stroke_width": number, "fill": string, "color": string, "symbol": string, "points": {"type": "array", "items": {"type": "array", "items": number}}, "text": string, "pill_label": string, "tone": {"type": "string", "enum": ["neutral", "accent", "success", "warning", "danger"]}, "size": {"type": "string", "enum": ["sm", "md", "lg"]}, "items": {"type": "array", "items": {"type": "object", "properties": {"text": string, "done": boolean}, "required": ["text"]}}}), &[])),
        tool("interrupt", "Interrupt active and queued desktop actions immediately (zero replay).", obj(json!({"reason": string}), &[])),
        tool("resume", "Clear interrupt state so desktop actions can continue.", obj(json!({}), &[])),
        tool("turn_ended", "Release per-thread desktop leases and clear active HUD overlay state.", obj(json!({"session_id": string, "turn_id": string}), &[])),
        tool("stream_status", "Inspect active capture stream and TargetCache metrics.", obj(json!({"pid": integer, "window_id": integer}), &[])),
        tool("clipboard_read", "Read clipboard text.", obj(json!({}), &[])),
        tool("clipboard_write", "Write clipboard text.", obj(json!({"text": string}), &["text"])),
    ]})
}
