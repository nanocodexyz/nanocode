use std::{
    collections::BTreeSet,
    fmt::Display,
    io::{BufRead, ErrorKind, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use crate::TranscriptItem;
use nanocode::{
    HarnessFamily, ModelSelection, ModelTransport, Mutability, ServiceTier, Thinking,
    antigravity::AntigravityHarness, pi::PiHarness, tools::mcp::McpServer,
};
use nanocode_agent_host::acp::{
    AcpBackend, AcpServer, ActiveSession, AgentInfo, ConfigOption, ConfigOptionValue, HostFuture,
    InitialConfigOption, LoadSessionRequest, LoadedSession, McpCapabilities, McpServerConfig,
    NewSessionRequest, PromptCapabilities, RpcError, SESSION_LIST_PAGE_SIZE, SelectOption,
    ServerCapabilities, SessionInfo, SessionListPage, decode_cursor, encode_cursor,
    format_unix_ms_iso8601,
};
use nanocode_platform::{spawn_blocking, spawn_task};
use nanocode_sync::{future::BoxFuture, mpsc};

use crate::{
    app,
    cli::{CodexOrchestrationArg, HarnessArg, SessionArgs},
    defaults, family, hedge_policy,
    host::{
        self, Gateway, Host, HostConfig, ModelClients, Result, Route, RunnerConfigs, Subagents,
    },
    models, runner_failure, sessions, working_state_policy,
};

type RpcResult<T> = std::result::Result<T, RpcError>;

trait RpcExt<T> {
    fn internal(self) -> RpcResult<T>;
    fn invalid(self) -> RpcResult<T>;
}

impl<T, E: Display> RpcExt<T> for std::result::Result<T, E> {
    fn internal(self) -> RpcResult<T> {
        self.map_err(|e| RpcError::internal(e.to_string()))
    }
    fn invalid(self) -> RpcResult<T> {
        self.map_err(|e| RpcError::invalid_params(e.to_string()))
    }
}

#[derive(Clone)]
struct Selection {
    route: Route,
    model: ModelSelection,
    thinking: Thinking,
    tier: ServiceTier,
}

impl Selection {
    fn clamp(&mut self) {
        let caps = self.model.capabilities(ModelTransport::Native);
        if !caps.supports_thinking(self.thinking) {
            self.thinking = self.model.default_thinking();
        }
        if !caps.supports_service_tier(self.tier) {
            self.tier = ServiceTier::Standard;
        }
    }
}

struct CliSessionState {
    shutdown: Box<dyn FnOnce() -> HostFuture<'static, ()> + Send>,
    sel: Selection,
}

struct CliAcpBackend {
    args: SessionArgs,
    home: PathBuf,
    clients: ModelClients,
    gateway: Option<Gateway>,
    runners: RunnerConfigs,
    working_state: Option<nanocode::oai::session::working_state::WorkingStatePolicy>,
    hedge: nanocode::hedge::HedgePolicy,
    default: Selection,
    default_workspace: PathBuf,
}

#[inline(never)]
pub(super) fn acp(
    args: Box<SessionArgs>,
    clients: ModelClients,
) -> BoxFuture<'static, Result<ExitCode>> {
    Box::pin(async move {
        let backend = CliAcpBackend::init(*args, clients).await?;
        let (in_tx, in_rx) = mpsc::channel::<String>(64);
        let (out_tx, mut out_rx) = mpsc::channel::<String>(256);
        let (stop_tx, mut stop_rx) = mpsc::channel::<()>(1);
        let reader = std::thread::Builder::new()
            .name("nanocode-acp-stdin".to_owned())
            .spawn(move || {
                let (mut stdin, mut raw) = (std::io::stdin().lock(), Vec::new());
                loop {
                    raw.clear();
                    match stdin.read_until(b'\n', &mut raw) {
                        Ok(0) => return,
                        Ok(_) => {
                            while matches!(raw.last(), Some(b'\n' | b'\r')) {
                                raw.pop();
                            }
                            let line = String::from_utf8(std::mem::take(&mut raw))
                                .unwrap_or_else(|_| "\u{FFFD}".to_owned());
                            if in_tx.blocking_send(line).is_err() {
                                return;
                            }
                        }
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Err(e) => {
                            let _ =
                                writeln!(std::io::stderr(), "nanocode acp: stdin read error: {e}");
                            return;
                        }
                    }
                }
            })?;
        let writer = std::thread::Builder::new()
            .name("nanocode-acp-stdout".to_owned())
            .spawn(move || {
                let mut stdout = std::io::stdout().lock();
                while let Some(line) = out_rx.blocking_recv() {
                    if stdout.write_all(line.as_bytes()).is_err()
                        || stdout.write_all(b"\n").is_err()
                        || stdout.flush().is_err()
                    {
                        return;
                    }
                }
            })?;
        let mut signals = Signals::listen()?;
        let mut run = Box::pin(AcpServer::new(backend).run_until(
            in_rx,
            out_tx,
            Box::pin(async move {
                let _ = stop_rx.recv().await;
            }),
        ));
        let outcome = nanocode_sync::select! {
            res = &mut run => res.map(|()| ExitCode::SUCCESS).map_err(|e| e.message.into()),
            status = signals.recv() => {
                drop(stop_tx);
                let _ = run.await;
                Ok(status)
            }
        };
        drop(reader);
        let _ = writer.join();
        outcome
    })
}

impl CliAcpBackend {
    async fn init(args: SessionArgs, clients: ModelClients) -> Result<Self> {
        let default_workspace = match &args.workspace {
            Some(path) => {
                let owned = path.clone();
                let disp = owned.display().to_string();
                spawn_blocking(move || std::fs::canonicalize(&owned))
                    .await?
                    .map_err(|e| format!("workspace {disp}: {e}"))?
            }
            None => std::env::current_dir()?,
        };
        let home = host::home_dir(args.home.as_deref())?;
        let gateway = host::gateway(&args.gateway)?;
        if args.cyber_access_program.is_some() && gateway.is_some() {
            return Err(
                "--cyber-access-program needs OpenAI itself; it is unavailable with --gateway"
                    .into(),
            );
        }
        if gateway.is_some() && clients.supplies_openai() {
            return Err(
                "this binary supplies its own Codex client; --gateway is unavailable".into(),
            );
        }
        let saved = defaults::load(&home).await?;
        let saved_harness = saved.harness()?;
        let saved_model = saved.model.clone().filter(|_| {
            !clients.has_session_endpoint()
                && args.model.is_none()
                && args.harness.is_none_or(|h| Some(h) == saved_harness)
        });
        let req_model = args.model.clone().or_else(|| saved_model.clone());
        let req_harness = args.harness.or_else(|| {
            saved_harness.filter(|_| !clients.has_session_endpoint() && args.model.is_none())
        });
        let antigravity = match req_harness {
            Some(h) => h == HarnessArg::Antigravity,
            None => {
                !clients.has_session_endpoint()
                    && req_model
                        .as_deref()
                        .is_some_and(|m| m.starts_with("gemini-"))
            }
        };
        if !antigravity
            && req_harness != Some(HarnessArg::Pi)
            && req_model
                .as_deref()
                .is_none_or(|m| clients.resolve(m).is_err())
        {
            clients.listed().await?;
        }
        let (route, model) = match (req_model.as_deref(), req_harness) {
            (m, Some(HarnessArg::Pi)) => (
                Route::Native,
                PiHarness::selection(m.unwrap_or(nanocode::pi::DEFAULT_MODEL).to_owned()),
            ),
            (m, _) if antigravity => (
                Route::Native,
                AntigravityHarness::selection(
                    m.unwrap_or(nanocode::antigravity::DEFAULT_MODEL).to_owned(),
                ),
            ),
            (Some(m), harness) => {
                let (route, mut model) = clients.resolve(m).map_err(|e| {
                    if saved_model.is_some() {
                        format!(
                            "the default model saved in {}: {e}; change it with nc default",
                            defaults::path(&home).display()
                        )
                        .into()
                    } else {
                        e
                    }
                })?;
                if let Some(h) = harness {
                    let fam = family(h);
                    if host::follows_harness(&clients, route, &model, &fam) {
                        model = host::on_harness(&model, &fam);
                    }
                    if fam != model.family() {
                        return Err(format!(
                            "model {} does not belong to the {fam} harness",
                            route.label(&model)
                        )
                        .into());
                    }
                }
                (route, model)
            }
            (None, harness) => (
                Route::Native,
                clients.default_model(harness.map(family).as_ref())?,
            ),
        };
        clients.check_auth_model(route, &model)?;
        if let Some(g) = &gateway
            && route == Route::Native
        {
            g.check(&model)?;
        }
        let defaulted =
            req_model.is_none() && req_harness.is_none() && clients.codex_models().is_none();
        let caps = model.capabilities(ModelTransport::Native);
        let saved_thinking = saved.thinking()?.filter(|t| caps.supports_thinking(*t));
        let saved_tier = saved.tier()?.filter(|t| caps.supports_service_tier(*t));
        let thinking = match (&args.thinking, saved_thinking) {
            (Some(v), _) => host::parse_thinking(v)?,
            (None, Some(t)) => t,
            (None, None) if defaulted && caps.supports_thinking(Thinking::Xhigh) => Thinking::Xhigh,
            (None, None) => model.default_thinking(),
        };
        caps.check_thinking(thinking)?;
        let tier = match &args.tier {
            Some(v) => host::parse_tier(v)?,
            None => saved_tier.unwrap_or(ServiceTier::Standard),
        };
        caps.check_service_tier(tier)?;
        nanocode::codex_tools::apply_patch::set_lenient_matching(args.lenient_patches);
        if let Some(ms) = args.min_wait_ms {
            nanocode_process::set_min_wait_ms(ms);
        }
        if let Some(secs) = args.time_limit {
            nanocode_process::set_time_limit(Duration::from_secs(secs));
        }
        let (runners, working_state, hedge) = (
            host::runner_configs(&args.remote)?,
            working_state_policy(&args)?,
            hedge_policy(&args)?,
        );
        Ok(Self {
            args,
            home,
            clients,
            gateway,
            runners,
            working_state,
            hedge,
            default: Selection {
                route,
                model,
                thinking,
                tier,
            },
            default_workspace,
        })
    }

    async fn build_host(
        &self,
        cwd: &Path,
        mcp_servers: &[McpServerConfig],
        model: &ModelSelection,
        thinking: Thinking,
    ) -> RpcResult<Host> {
        let workspace = resolve_directory(cwd).await?;
        let mut clients = self.clients.clone();
        for server in mcp_servers {
            match server {
                McpServerConfig::Stdio {
                    name,
                    command,
                    args,
                    env,
                } => {
                    let built = env.iter().fold(
                        McpServer::stdio(command.clone())
                            .args(args.clone())
                            .cwd(workspace.clone()),
                        |b, v| b.env(v.name.clone(), v.value.clone()),
                    );
                    clients = clients.replace_mcp_server(name.clone(), built);
                }
                McpServerConfig::Http { name, url, headers } => {
                    let built = headers.iter().fold(McpServer::http(url.clone()), |b, h| {
                        b.header(h.name.clone(), h.value.clone())
                    });
                    clients = clients.replace_mcp_server(name.clone(), built);
                }
                McpServerConfig::Sse { name, .. } => {
                    return Err(RpcError::invalid_params(format!(
                        "SSE MCP transport is not supported for server {name}"
                    )));
                }
            }
        }
        let max_output_tokens = self
            .args
            .max_output_tokens
            .map(u32::try_from)
            .transpose()
            .map_err(|e| RpcError::invalid_params(format!("--max-output-tokens: {e}")))?;
        let tool_output_token_limit = self
            .args
            .tool_output_token_limit
            .map(usize::try_from)
            .transpose()
            .map_err(|e| RpcError::invalid_params(format!("--tool-output-token-limit: {e}")))?;
        let (store, gates) = if self.args.ephemeral {
            (None, None)
        } else {
            let (s, g) = host::open_gate_store(&self.home, model, true)
                .await
                .internal()?;
            (Some(s), Some(g))
        };
        let host = Host::build(
            HostConfig {
                workspace,
                store,
                gates,
                subagents: match (self.args.no_subagents, self.args.subagents) {
                    (true, _) => Subagents::Off,
                    (false, false) => Subagents::NativeModels,
                    (false, true) => Subagents::AllModels,
                },
                runners: self.runners.runners.clone(),
                runner_servers: self.runners.servers.clone(),
                gateway: self.gateway.clone(),
                google: self.args.google.clone(),
                clients,
                headless: true,
                cyber_access_program: self.args.cyber_access_program.map(Into::into),
                context_window: self.args.context_window,
                max_output_tokens,
                spend_cap: host::spend_cap(self.args.spend_cap.as_deref(), model).invalid()?,
                compact_instructions: self.args.compact_instructions,
                codex_direct: self.args.codex_orchestration == Some(CodexOrchestrationArg::Direct),
                direct_tools: self
                    .args
                    .direct_tools
                    .iter()
                    .flat_map(|n| n.split(','))
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .map(str::to_owned)
                    .collect(),
                codesign: !self.args.no_codesign,
                no_reasoning_replay: self.args.no_reasoning_replay,
                tool_output_token_limit,
                lean_tool_arguments: self.args.lean_tool_arguments,
                working_state: self.working_state,
                hedge: self.hedge,
            },
            model,
            thinking,
        )
        .await
        .internal()?;
        let mut runner_events = host.runtime.runner_events();
        if let Err(error) = host.runtime.initialize_runners().await {
            let mut failures = Vec::new();
            while let Ok(event) = runner_events.try_recv() {
                failures.extend(runner_failure(&event));
            }
            let _ = host.runtime.shutdown().await;
            return Err(RpcError::internal(if failures.is_empty() {
                error.to_string()
            } else {
                failures.join("; ")
            }));
        }
        spawn_task(async move {
            while let Some(event) = runner_events.recv().await {
                if let Some(failure) = runner_failure(&event) {
                    let _ = writeln!(std::io::stderr(), "nanocode acp: {failure}");
                }
            }
        });
        Ok(host)
    }

    async fn open_stored(
        &self,
        session_id: &str,
        method: &str,
        with_checkpoint: bool,
    ) -> RpcResult<(Selection, Option<PathBuf>, Vec<TranscriptItem>)> {
        if self.args.ephemeral {
            return Err(RpcError::method_not_found(method));
        }
        let (store, _gates) = host::open_gate_store(&self.home, &self.default.model, true)
            .await
            .internal()?;
        let mut stored = match store.load(session_id).await {
            Ok(s) => s,
            Err(nanocode::durability::Error::SessionNotFound { .. }) => {
                return Err(RpcError::session_not_found(session_id));
            }
            Err(e) => return Err(RpcError::internal(e.to_string())),
        };
        let record = &stored.summary.record;
        let model = record.model.clone();
        let route = Route::of(record.provider.as_deref()).internal()?;
        let (workspace, init) = (record.workspace.clone(), record.initial);
        let (thinking, tier, history) = if with_checkpoint {
            (
                stored
                    .checkpoint_thinking()
                    .internal()?
                    .or_else(|| init.map(|i| i.thinking))
                    .unwrap_or_else(|| model.default_thinking()),
                stored
                    .checkpoint_service_tier()
                    .internal()?
                    .or_else(|| init.map(|i| i.service_tier))
                    .unwrap_or(ServiceTier::Standard),
                stored.take_transcript().internal()?,
            )
        } else {
            (
                init.map_or_else(|| model.default_thinking(), |i| i.thinking),
                init.map_or(ServiceTier::Standard, |i| i.service_tier),
                Vec::new(),
            )
        };
        Ok((
            Selection {
                route,
                model,
                thinking,
                tier,
            },
            workspace,
            history,
        ))
    }

    fn check_route(&self, session_id: &str, sel: &Selection) -> RpcResult<()> {
        if !self.clients.serves_route(sel.route) {
            return Err(RpcError::internal(format!(
                "session {session_id} runs {}, which this build does not offer",
                sel.route.label(&sel.model)
            )));
        }
        Ok(())
    }

    async fn open_session(
        &self,
        cwd: &Path,
        mcp_servers: &[McpServerConfig],
        options: &[InitialConfigOption],
        mut sel: Selection,
        reopen_id: Option<&str>,
    ) -> RpcResult<ActiveSession<CliSessionState>> {
        if reopen_id.is_none() {
            self.apply_initial_options(options, &mut sel, true, true);
        }
        let host = self
            .build_host(cwd, mcp_servers, &sel.model, sel.thinking)
            .await?;
        let started = match reopen_id {
            Some(id) => {
                host.reopen_gates(id, &sel.model, sel.thinking, sel.route)
                    .await
            }
            None => host.start(&sel.model, sel.thinking, sel.route).await,
        };
        let (agent, _events) = match started {
            Ok(s) => s,
            Err(e) => {
                let _ = host.runtime.shutdown().await;
                return Err(RpcError::internal(e.to_string()));
            }
        };
        let mutable = agent.capabilities().model != Mutability::Fixed;
        let apply_res: RpcResult<()> = if reopen_id.is_some() {
            let prev = sel.clone();
            self.apply_initial_options(options, &mut sel, false, mutable);
            async {
                if sel.model != prev.model {
                    agent
                        .set_harness_model(sel.model.clone())
                        .await
                        .internal()?;
                }
                if sel.thinking != prev.thinking {
                    agent.set_thinking(sel.thinking).await.internal()?;
                }
                if sel.tier != prev.tier || sel.tier != ServiceTier::Standard {
                    app::apply_tier(&agent, &sel.model, sel.tier)
                        .await
                        .internal()?;
                }
                Ok(())
            }
            .await
        } else {
            app::apply_tier(&agent, &sel.model, sel.tier)
                .await
                .internal()
        };
        if let Err(err) = apply_res {
            let _ = agent.shutdown().await;
            let _ = host.runtime.shutdown().await;
            return Err(err);
        }
        let session_id = agent.session_id().to_owned();
        let config_options = self.config_options(&sel, false, mutable);
        let context_window_tokens = self.context_window_tokens(&sel.model);
        let shutdown = Box::new(move || {
            Box::pin(async move {
                let _ = host.runtime.shutdown().await;
            }) as HostFuture<'static, ()>
        });
        Ok(ActiveSession {
            session_id,
            agent,
            context_window_tokens,
            config_options,
            state: CliSessionState { shutdown, sel },
        })
    }

    fn config_options(
        &self,
        sel: &Selection,
        include_harness: bool,
        mutable_model: bool,
    ) -> Vec<ConfigOption> {
        let mut options = Vec::with_capacity(if include_harness { 4 } else { 3 });
        if include_harness {
            let fam = sel.model.family();
            let cur = if fam == HarnessFamily::Claude {
                "claude"
            } else if fam.as_str() == nanocode::antigravity::FAMILY {
                "antigravity"
            } else if fam.as_str() == nanocode::pi::FAMILY {
                "pi"
            } else if fam.as_str() == nanocode::freehand::FAMILY {
                "freehand"
            } else {
                "codex"
            };
            options.push(select_cfg(
                [
                    "harness",
                    "Harness",
                    "Agent harness used for new sessions",
                    "_harness",
                ],
                cur,
                [
                    ("codex", "Codex"),
                    ("claude", "Claude"),
                    ("antigravity", "Antigravity"),
                    ("pi", "Pi"),
                    ("freehand", "Freehand"),
                ]
                .into_iter()
                .map(|(v, n)| select_opt(v, n, None))
                .collect(),
            ));
        }
        let cur_model = sel.route.label(&sel.model);
        let (mut choices, mut seen) = (Vec::new(), BTreeSet::new());
        if mutable_model {
            for group in models::catalog(&self.clients) {
                for (offered, candidate, about) in group.models {
                    if offered != sel.route
                        || candidate.family() != sel.model.family()
                        || !self.gateway_allows(offered, &candidate)
                    {
                        continue;
                    }
                    let val = offered.label(&candidate);
                    if seen.insert(val.clone()) {
                        choices.push(select_opt(val, model_picker_label(&candidate), about));
                    }
                }
            }
        }
        if seen.insert(cur_model.clone()) {
            choices.insert(
                0,
                select_opt(cur_model.clone(), model_picker_label(&sel.model), None),
            );
        }
        options.push(select_cfg(
            ["model", "Model", "Model used for this session", "model"],
            cur_model,
            choices,
        ));
        let caps = sel.model.capabilities(ModelTransport::Native);
        options.push(select_cfg(
            [
                "thinking",
                "Thinking",
                "Reasoning effort level",
                "thought_level",
            ],
            sel.thinking.as_str(),
            caps.thinking()
                .map(|l| select_opt(l.as_str(), l.as_str(), None))
                .collect(),
        ));
        options.push(select_cfg(
            ["tier", "Speed", "Service speed tier", "speed"],
            sel.tier.as_str(),
            [
                ServiceTier::Standard,
                ServiceTier::Fast,
                ServiceTier::Ultrafast,
            ]
            .into_iter()
            .filter(|t| caps.supports_service_tier(*t))
            .map(|t| select_opt(t.as_str(), t.as_str(), None))
            .collect(),
        ));
        options
    }

    fn resolve_config_model(
        &self,
        selected: &str,
        current_family: &HarnessFamily,
    ) -> RpcResult<(Route, ModelSelection)> {
        let trimmed = selected.trim();
        if trimmed.is_empty() {
            return Err(RpcError::invalid_params("model value must not be empty"));
        }
        if current_family.as_str() == nanocode::pi::FAMILY {
            return Ok((Route::Native, PiHarness::selection(trimmed.to_owned())));
        }
        if current_family.as_str() == nanocode::antigravity::FAMILY
            || trimmed.starts_with("gemini-")
        {
            return Ok((
                Route::Native,
                AntigravityHarness::selection(trimmed.to_owned()),
            ));
        }
        self.clients.resolve(trimmed).invalid()
    }

    fn apply_initial_options(
        &self,
        entries: &[InitialConfigOption],
        sel: &mut Selection,
        allow_harness: bool,
        allow_model: bool,
    ) {
        if allow_harness {
            for s in selected_values(entries, "harness") {
                let Some(h) = HarnessArg::named(s) else {
                    continue;
                };
                let fam = family(h);
                let next = match h {
                    HarnessArg::Pi => {
                        Ok(PiHarness::selection(nanocode::pi::DEFAULT_MODEL.to_owned()))
                    }
                    HarnessArg::Antigravity => Ok(AntigravityHarness::selection(
                        nanocode::antigravity::DEFAULT_MODEL.to_owned(),
                    )),
                    _ => self.clients.default_model(Some(&fam)),
                };
                if let Ok(m) = next
                    && self.gateway_allows(Route::Native, &m)
                {
                    sel.route = Route::Native;
                    sel.model = m;
                    sel.clamp();
                } else if host::follows_harness(&self.clients, sel.route, &sel.model, &fam) {
                    let m = host::on_harness(&sel.model, &fam);
                    if self.gateway_allows(sel.route, &m) {
                        sel.model = m;
                        sel.clamp();
                    }
                }
            }
        }
        if allow_harness || allow_model {
            for s in selected_values(entries, "model") {
                if let Ok((r, m)) = self.resolve_config_model(s, &sel.model.family())
                    && (allow_harness
                        || (allow_model && m.family() == sel.model.family() && r == sel.route))
                    && self.gateway_allows(r, &m)
                {
                    sel.route = r;
                    sel.model = m;
                    sel.clamp();
                }
            }
        }
        let caps = sel.model.capabilities(ModelTransport::Native);
        for s in selected_values(entries, "thinking") {
            if let Ok(t) = host::parse_thinking(s)
                && caps.supports_thinking(t)
            {
                sel.thinking = t;
            }
        }
        for s in selected_values(entries, "tier") {
            if let Ok(t) = host::parse_tier(s)
                && caps.supports_service_tier(t)
            {
                sel.tier = t;
            }
        }
    }

    fn gateway_allows(&self, route: Route, model: &ModelSelection) -> bool {
        self.clients.check_auth_model(route, model).is_ok()
            && self
                .gateway
                .as_ref()
                .is_none_or(|g| route != Route::Native || g.check(model).is_ok())
    }

    fn context_window_tokens(&self, model: &ModelSelection) -> u64 {
        self.args
            .context_window
            .unwrap_or_else(|| self.clients.context_window_for(model))
    }
}

impl AcpBackend for CliAcpBackend {
    type SessionState = CliSessionState;

    fn capabilities(&self) -> ServerCapabilities {
        ServerCapabilities {
            load_session: !self.args.ephemeral,
            list_sessions: !self.args.ephemeral,
            session_options: true,
            prompt: PromptCapabilities {
                image: true,
                audio: false,
                embedded_context: true,
            },
            mcp: McpCapabilities {
                http: true,
                sse: false,
            },
        }
    }

    fn agent_info(&self) -> AgentInfo {
        AgentInfo {
            name: "nanocode".to_owned(),
            title: "Nanocode".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
        }
    }

    fn session_options<'a>(
        &'a self,
        cwd: &'a Path,
        session_id: Option<&'a str>,
    ) -> HostFuture<'a, RpcResult<Vec<ConfigOption>>> {
        Box::pin(async move {
            let _ = resolve_directory(cwd).await?;
            let Some(id) = session_id else {
                return Ok(self.config_options(&self.default, true, true));
            };
            let (sel, _, _) = self.open_stored(id, "session/options", false).await?;
            Ok(self.config_options(&sel, false, false))
        })
    }

    fn new_session<'a>(
        &'a self,
        req: NewSessionRequest,
    ) -> HostFuture<'a, RpcResult<ActiveSession<Self::SessionState>>> {
        Box::pin(async move {
            self.open_session(
                &req.cwd,
                &req.mcp_servers,
                &req.config_options,
                self.default.clone(),
                None,
            )
            .await
        })
    }

    fn prepare_load_session<'a>(
        &'a self,
        req: &'a LoadSessionRequest,
    ) -> HostFuture<'a, RpcResult<()>> {
        Box::pin(async move {
            if self.args.ephemeral {
                return Err(RpcError::method_not_found("session/load"));
            }
            let workspace = resolve_directory(&req.cwd).await?;
            let (sel, recorded, _) = self
                .open_stored(&req.session_id, "session/load", false)
                .await?;
            if let Some(recorded) = recorded.as_deref()
                && recorded != workspace.as_path()
            {
                return Err(RpcError::invalid_params(format!(
                    "session {} belongs to workspace {}, not {}",
                    req.session_id,
                    recorded.display(),
                    workspace.display()
                )));
            }
            self.check_route(&req.session_id, &sel)
        })
    }

    fn load_session<'a>(
        &'a self,
        req: LoadSessionRequest,
    ) -> HostFuture<'a, RpcResult<LoadedSession<Self::SessionState>>> {
        Box::pin(async move {
            if self.args.ephemeral {
                return Err(RpcError::method_not_found("session/load"));
            }
            let _ = resolve_directory(&req.cwd).await?;
            let (sel, _, history) = self
                .open_stored(&req.session_id, "session/load", true)
                .await?;
            self.check_route(&req.session_id, &sel)?;
            let session = self
                .open_session(
                    &req.cwd,
                    &req.mcp_servers,
                    &req.config_options,
                    sel,
                    Some(&req.session_id),
                )
                .await?;
            Ok(LoadedSession { session, history })
        })
    }

    fn list_sessions<'a>(
        &'a self,
        cwd: Option<&'a Path>,
        cursor: Option<&'a str>,
    ) -> HostFuture<'a, RpcResult<SessionListPage>> {
        Box::pin(async move {
            if self.args.ephemeral {
                return Err(RpcError::method_not_found("session/list"));
            }
            let store = host::open_gate_listing(&self.home, Some(&self.default.model))
                .await
                .internal()?;
            let offset = cursor.map(decode_cursor).transpose()?.unwrap_or(0);
            let filter = match cwd {
                Some(path) => {
                    let owned = path.to_path_buf();
                    let fb = owned.clone();
                    Some(
                        spawn_blocking(move || std::fs::canonicalize(&owned).unwrap_or(owned))
                            .await
                            .unwrap_or(fb),
                    )
                }
                None => None,
            };
            let page_end = offset.saturating_add(SESSION_LIST_PAGE_SIZE);
            let all = store
                .list_page(filter.as_deref(), page_end.saturating_add(1), |r| {
                    sessions::user_facing(r.lineage.origin)
                })
                .await
                .internal()?;
            let slice = if offset < all.len() {
                &all[offset..page_end.min(all.len())]
            } else {
                &[]
            };
            let sessions = slice
                .iter()
                .map(|s| {
                    let r = &s.record;
                    SessionInfo {
                        session_id: r.session_id.clone(),
                        cwd: r
                            .workspace
                            .as_deref()
                            .unwrap_or(self.default_workspace.as_path())
                            .display()
                            .to_string(),
                        title: r
                            .title
                            .clone()
                            .or_else(|| s.preview.clone())
                            .map(|t| t.lines().next().unwrap_or_default().to_owned())
                            .filter(|t| !t.trim().is_empty()),
                        updated_at: Some(format_unix_ms_iso8601(r.updated_at_ms)),
                    }
                })
                .collect();
            Ok(SessionListPage {
                sessions,
                next_cursor: (all.len() > page_end).then(|| encode_cursor(page_end)),
            })
        })
    }

    fn set_config_option<'a>(
        &'a self,
        session: &'a mut ActiveSession<Self::SessionState>,
        config_id: &'a str,
        value: &'a ConfigOptionValue,
    ) -> HostFuture<'a, RpcResult<Vec<ConfigOption>>> {
        Box::pin(async move {
            let ConfigOptionValue::Select(selected) = value else {
                return Err(RpcError::invalid_params(format!(
                    "config option {config_id} requires a string value"
                )));
            };
            let mutable = session.agent.capabilities().model != Mutability::Fixed;
            let sel = &mut session.state.sel;
            match config_id {
                "thinking" => {
                    let t = host::parse_thinking(selected).invalid()?;
                    sel.model
                        .capabilities(ModelTransport::Native)
                        .check_thinking(t)
                        .invalid()?;
                    session.agent.set_thinking(t).await.internal()?;
                    sel.thinking = t;
                }
                "tier" => {
                    let t = host::parse_tier(selected).invalid()?;
                    sel.model
                        .capabilities(ModelTransport::Native)
                        .check_service_tier(t)
                        .invalid()?;
                    app::apply_tier(&session.agent, &sel.model, t)
                        .await
                        .internal()?;
                    sel.tier = t;
                }
                "model" => {
                    let (route, model) =
                        self.resolve_config_model(selected, &sel.model.family())?;
                    if route != sel.route || model != sel.model {
                        if !mutable {
                            return Err(RpcError::invalid_params(
                                "model is fixed for this session; start a new session to change models",
                            ));
                        }
                        if model.family() != sel.model.family()
                            || route != sel.route
                            || !self.gateway_allows(route, &model)
                        {
                            return Err(RpcError::invalid_params(
                                "switching to a different harness, route, or disallowed model is not supported mid-session",
                            ));
                        }
                        session
                            .agent
                            .set_harness_model(model.clone())
                            .await
                            .invalid()?;
                        let (prev_thinking, prev_tier) = (sel.thinking, sel.tier);
                        sel.model = model;
                        sel.clamp();
                        if sel.thinking != prev_thinking {
                            session.agent.set_thinking(sel.thinking).await.internal()?;
                        }
                        if sel.tier != prev_tier {
                            app::apply_tier(&session.agent, &sel.model, sel.tier)
                                .await
                                .internal()?;
                        }
                        session.context_window_tokens = self.context_window_tokens(&sel.model);
                    }
                }
                other => {
                    return Err(RpcError::invalid_params(format!(
                        "unknown config option: {other}"
                    )));
                }
            }
            Ok(self.config_options(&session.state.sel, false, mutable))
        })
    }

    fn close_session<'a>(
        &'a self,
        session: ActiveSession<Self::SessionState>,
    ) -> HostFuture<'a, RpcResult<()>> {
        Box::pin(async move {
            let _ = session.agent.flush().await;
            let _ = session.agent.shutdown().await;
            (session.state.shutdown)().await;
            Ok(())
        })
    }

    fn shutdown<'a>(&'a self) -> HostFuture<'a, RpcResult<()>> {
        Box::pin(async move { Ok(()) })
    }
}

fn selected_values<'a>(
    entries: &'a [InitialConfigOption],
    id: &'a str,
) -> impl Iterator<Item = &'a str> {
    entries
        .iter()
        .filter_map(move |e| match (&e.config_id, &e.value) {
            (cfg, ConfigOptionValue::Select(s)) if cfg == id => Some(s.as_str()),
            _ => None,
        })
}

async fn resolve_directory(cwd: &Path) -> RpcResult<PathBuf> {
    if !cwd.is_absolute() {
        return Err(RpcError::invalid_params(format!(
            "cwd must be an absolute path: {}",
            cwd.display()
        )));
    }
    let owned = cwd.to_path_buf();
    let display = owned.display().to_string();
    let (canonical, is_dir) = spawn_blocking(move || {
        let canonical = std::fs::canonicalize(&owned)?;
        Ok::<_, std::io::Error>((canonical.clone(), canonical.is_dir()))
    })
    .await
    .map_err(|e| RpcError::internal(format!("cwd {display}: {e}")))?
    .map_err(|e| RpcError::invalid_params(format!("cwd {display}: {e}")))?;
    if !is_dir {
        return Err(RpcError::invalid_params(format!(
            "cwd is not a directory: {}",
            canonical.display()
        )));
    }
    Ok(canonical)
}

fn model_picker_label(model: &ModelSelection) -> String {
    let label = model.display_name();
    if label == "The selected model" && !model.model.is_empty() {
        model.model.clone()
    } else {
        label.to_owned()
    }
}

fn select_opt(
    value: impl Into<String>,
    name: impl Into<String>,
    description: Option<String>,
) -> SelectOption {
    SelectOption {
        value: value.into(),
        name: name.into(),
        description,
    }
}

fn select_cfg(
    [id, name, desc, cat]: [&str; 4],
    current_value: impl Into<String>,
    options: Vec<SelectOption>,
) -> ConfigOption {
    ConfigOption {
        id: id.to_owned(),
        name: name.to_owned(),
        description: Some(desc.to_owned()),
        category: Some(cat.to_owned()),
        kind: "select".to_owned(),
        current_value: current_value.into(),
        options,
    }
}

struct Signals {
    #[cfg(unix)]
    terminate: nanocode_executor::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: nanocode_executor::signal::unix::Signal,
    #[cfg(unix)]
    hangup: nanocode_executor::signal::unix::Signal,
}

impl Signals {
    fn listen() -> std::io::Result<Self> {
        #[cfg(unix)]
        use nanocode_executor::signal::unix::{SignalKind, signal};
        Ok(Self {
            #[cfg(unix)]
            terminate: signal(SignalKind::terminate())?,
            #[cfg(unix)]
            interrupt: signal(SignalKind::interrupt())?,
            #[cfg(unix)]
            hangup: signal(SignalKind::hangup())?,
        })
    }

    async fn recv(&mut self) -> ExitCode {
        #[cfg(unix)]
        {
            use nanocode_sys::libc::{SIGHUP, SIGINT, SIGTERM};
            nanocode_sync::select! {
                _ = self.terminate.recv() => ExitCode::from(128 + SIGTERM as u8),
                _ = self.interrupt.recv() => ExitCode::from(128 + SIGINT as u8),
                _ = self.hangup.recv() => ExitCode::from(128 + SIGHUP as u8),
            }
        }
        #[cfg(not(unix))]
        std::future::pending().await
    }
}
