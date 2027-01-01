#![cfg(not(target_family = "wasm"))]
mod acp;
mod actions;
mod app;
mod attempts;
mod cli;
mod commands;
#[cfg(unix)]
mod cua;
mod custom_endpoint;
mod defaults;
mod events;
mod exec;
mod extras;
mod focus;
mod help;
mod history;
mod host;
mod login;
mod models;
mod naming;
mod nvim;
mod offline;
mod opencode_console;
mod opencode_go;
mod openrouter;
mod python;
mod rewind;
mod rex;
mod rex_mentions;
mod sessions;
mod setup;
mod side;
mod slash;
mod split;
mod stream;
mod telemetry;
mod tempo;
mod turn_spans;
mod update;
mod vertex_claude;
mod view;
mod wallet;
use crate::{
    cli::{
        Cli, Command, GatewayArgs, HandArgs, HarnessArg, LogArgs, LogCommand, NotifyArg,
        SessionArgs, SessionsArgs,
    },
    host::{Host, HostConfig, Result, Route},
};
pub use host::{ModelClients, Panel};
use nanocode::{
    ModelSelection, ServiceTier, Thinking, agent::events::SharedTextDelta,
    durability::TranscriptItem, tools::mcp::McpServer,
};
use nanocode_sync::{FutureExt, StreamExt};
use nanocode_tui::ui::widgets::{Paragraph, Widget, Wrap};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io::{IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, Instant},
};
pub const RESUME_TOKEN: &str = "OSC7577_TOKEN";
pub(crate) const MCP_CONFIG_FILE: &str = "mcp.json";
const PIPED_PROMPT_WAIT: Duration = Duration::from_secs(3);
const PIPED_PROMPT_LIMIT: usize = 10 * 1024 * 1024;
const ESCALATION_PROMPT: &str = "Continue.";
const EDIT_TOOLS: [&str; 5] = ["Edit", "MultiEdit", "NotebookEdit", "Write", "apply_patch"];
const WRITE_MARKS: [&str; 12] = [
    "> ",
    ">>",
    "<<",
    "tee ",
    "sed -i",
    "apply_patch",
    "write",
    "mv ",
    "cp ",
    "rm ",
    "mkdir ",
    "touch ",
];
const TELEMETRY_SHUTDOWN: Duration = Duration::from_millis(500);
const PATCH_UTILITY: psh_engine::util::UtilEntry = psh_engine::util::UtilEntry {
    destructive: false,
    mode: psh_engine::util::Mode::PathFallback,
    names: &["apply_patch", "applypatch"],
    run: |ctx, argv| {
        Box::pin(ctx.run_blocking(
            psh_engine::util::BlockingOptions { stdin: true },
            argv.to_vec(),
            apply_patch_body,
        ))
    },
};
const SHELL_UTILITIES: &[psh_engine::util::UtilEntry] = &[PATCH_UTILITY, python::UTILITY];
fn apply_patch_body(ctx: &mut psh_engine::util::SyncCtx, argv: Vec<Vec<u8>>) -> i32 {
    let patch = match argv.as_slice() {
        [_] => {
            let mut buf = Vec::new();
            if let Err(error) = ctx.stdin().read_to_end(&mut buf) {
                ctx.error_raw(
                    format!("Error: Failed to read PATCH from stdin.\n{error}\n").as_bytes(),
                );
                return 1;
            }
            if buf.is_empty() {
                ctx.error_raw(b"Usage: apply_patch 'PATCH'\n       echo 'PATCH' | apply-patch\n");
                return 2;
            }
            buf
        }
        [_, patch] => patch.clone(),
        _ => {
            ctx.error_raw(b"Error: apply_patch accepts exactly one argument.\n");
            return 2;
        }
    };
    let Ok(patch) = String::from_utf8(patch) else {
        ctx.error_raw(b"Error: apply_patch requires a UTF-8 PATCH argument.\n");
        return 1;
    };
    let directory = match ctx.native_path(ctx.cwd()) {
        Some(Ok(dir)) => dir,
        Some(Err(error)) => {
            ctx.error(&error.to_string());
            return 1;
        }
        None => {
            ctx.error("needs the machine's own files");
            return 1;
        }
    };
    ctx.no_replay();
    match nanocode::codex_tools::apply_patch::apply(&patch, &directory) {
        Ok(summary) => i32::from(ctx.write(summary.as_bytes()).is_err()),
        Err(error) => {
            ctx.error_raw(format!("{error}\n").as_bytes());
            1
        }
    }
}
fn cell_setting<T: std::str::FromStr>(name: &str) -> std::result::Result<Option<T>, String> {
    let Some(value) = std::env::var_os(name) else {
        return Ok(None);
    };
    value
        .to_str()
        .and_then(|v| v.trim().parse().ok())
        .map(Some)
        .ok_or_else(|| format!("{name} must be a whole number, not {value:?}"))
}
fn apply_cell_settings() -> std::result::Result<(), String> {
    if let Some(bytes) = cell_setting("NANOCODE_CELL_MEMORY")? {
        nanocode::code_mode::set_cell_memory(bytes);
    }
    if let Some(checks) = cell_setting("NANOCODE_CELL_INTERRUPT_CHECKS")? {
        nanocode::code_mode::set_interrupt_checks(checks);
    }
    Ok(())
}
fn apply_mcp_config(
    clients: ModelClients,
    home: &Path,
) -> std::result::Result<ModelClients, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct Config {
        mcp_servers: BTreeMap<String, Value>,
    }
    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
    enum Server {
        Stdio {
            command: String,
            #[serde(default)]
            args: Vec<String>,
            #[serde(default)]
            env: BTreeMap<String, String>,
            cwd: Option<String>,
        },
        Http {
            url: String,
            #[serde(default)]
            headers: BTreeMap<String, String>,
        },
    }
    let path = home.join(MCP_CONFIG_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(clients),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    let config: Config =
        serde_json::from_str(&text).map_err(|error| format!("{}: {error}", path.display()))?;
    config
        .mcp_servers
        .into_iter()
        .try_fold(clients, |clients, (name, mut entry)| {
            if let Value::Object(fields) = &mut entry
                && !fields.contains_key("type")
            {
                fields.insert("type".to_owned(), Value::from("stdio"));
            }
            let server = serde_json::from_value::<Server>(entry)
                .map_err(|error| format!("{}: server {name}: {error}", path.display()))?;
            let built = match server {
                Server::Stdio {
                    command,
                    args,
                    env,
                    cwd,
                } => {
                    let s = env
                        .into_iter()
                        .fold(McpServer::stdio(command).args(args), |s, (k, v)| {
                            s.env(k, v)
                        });
                    if let Some(cwd) = cwd { s.cwd(cwd) } else { s }
                }
                Server::Http { url, headers } => headers
                    .into_iter()
                    .fold(McpServer::http(url), |s, (k, v)| s.header(k, v)),
            };
            Ok(clients.mcp_server(name, built))
        })
}
#[cfg(target_os = "linux")]
fn hide_arguments() -> std::io::Result<()> {
    use std::{ffi::CString, fs::OpenOptions, io, os::unix::fs::FileExt as _};
    const WORD: usize = size_of::<usize>();
    let stat = std::fs::read_to_string("/proc/self/stat")?;
    let fields: Vec<&str> = stat
        .trim_end()
        .rsplit_once(") ")
        .ok_or_else(|| io::Error::other("/proc/self/stat has no command name"))?
        .1
        .split(' ')
        .collect();
    let field = |n: usize| {
        fields
            .get(n - 3)
            .and_then(|v| v.parse::<u64>().ok())
            .ok_or_else(|| io::Error::other(format!("/proc/self/stat has no address in field {n}")))
    };
    let (stack, start, end) = (field(28)?, field(48)?, field(49)?);
    let mem = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/proc/self/mem")?;
    let mut area = vec![0; usize::try_from(end - start).map_err(io::Error::other)?];
    mem.read_exact_at(&mut area, start)?;
    let args: Vec<&[u8]> = area
        .strip_suffix(&[0])
        .ok_or_else(|| io::Error::other("the argument area was already rewritten"))?
        .split(|b| *b == 0)
        .collect();
    let mut word = [0; WORD];
    mem.read_exact_at(&mut word, stack)?;
    let count = usize::from_ne_bytes(word);
    let skipped = args
        .len()
        .checked_sub(count)
        .filter(|&s| s < args.len())
        .ok_or_else(|| {
            io::Error::other("the argument area does not hold the arguments exec gave")
        })?;
    let mut slots = vec![0; count * WORD];
    mem.read_exact_at(&mut slots, stack + WORD as u64)?;
    let mut offset = start;
    for (index, arg) in args.iter().enumerate() {
        if let Some(shifted) = index.checked_sub(skipped) {
            let slot = &mut slots[shifted * WORD..(shifted + 1) * WORD];
            if usize::from_ne_bytes(slot.try_into().map_err(io::Error::other)?) as u64 != offset {
                return Err(io::Error::other("argv does not point at the argument area"));
            }
            let copy = Box::leak(
                CString::new(*arg)
                    .map_err(io::Error::other)?
                    .into_boxed_c_str(),
            );
            slot.copy_from_slice(&(copy.as_ptr() as usize).to_ne_bytes());
        }
        offset += arg.len() as u64 + 1;
    }
    mem.write_all_at(&slots, stack + WORD as u64)?;
    let shown = args[0].len() + 1;
    mem.write_all_at(&vec![0; area.len() - shown], start + shown as u64)
}
fn session_gateway(cli: &Cli) -> Option<GatewayArgs> {
    match &cli.command {
        None | Some(Command::Models { .. } | Command::Resume { .. } | Command::Default { .. }) => {
            Some(cli.session.gateway.clone())
        }
        Some(Command::Acp(args) | Command::Exec(args)) => {
            Some(args.clone().or(cli.session.clone()).gateway)
        }
        _ => None,
    }
}
fn cli_home(cli: &Cli) -> Result<PathBuf> {
    let explicit = match &cli.command {
        Some(Command::Acp(a) | Command::Exec(a)) => a.home.as_deref(),
        Some(Command::Sessions(a)) => a.home.as_deref(),
        Some(Command::Log(LogArgs {
            command: LogCommand::Dump(a),
        })) => a.home.as_deref(),
        _ => None,
    }
    .or(cli.session.home.as_deref());
    host::home_dir(explicit)
}
fn install_telemetry(
    cli: &Cli,
    home: &Path,
) -> Result<Option<nanocode_observability::ObservabilityGuard>> {
    let build = |local_files: bool| {
        let args = &cli.observability;
        let interactive = !matches!(
            cli.command,
            Some(
                Command::Acp(_)
                    | Command::Exec(_)
                    | Command::Hand(_)
                    | Command::Sessions(_)
                    | Command::Log(_)
                    | Command::Models { .. }
                    | Command::Default { .. }
            )
        ) && !is_cua(cli);
        let output = match (args.log_filter().is_some(), interactive, local_files) {
            (false, _, _) | (true, true, false) => nanocode_observability::LogOutput::Disabled,
            (true, false, _) => nanocode_observability::LogOutput::Stderr,
            (true, true, true) => {
                nanocode_observability::LogOutput::File(home.join("log").join("nanocode.log"))
            }
        };
        let telemetry = if matches!(
            cli.command,
            Some(Command::Hand(_) | Command::Sessions(_) | Command::Log(_))
        ) {
            nanocode_observability::Telemetry::Off
        } else {
            nanocode_observability::Telemetry::Agent
        };
        let builder = args
            .builder("nanocode", env!("CARGO_PKG_VERSION"), output, telemetry)
            .shutdown_timeout(TELEMETRY_SHUTDOWN);
        if local_files {
            builder.otlp_directory(home.join("log").join("otel"))
        } else {
            builder
        }
    };
    match build(true).install() {
        Err(nanocode_observability::ObservabilityError::LocalFile(path, error))
            if path.starts_with(home) =>
        {
            eprintln!(
                "nanocode: running without local logs and telemetry: cannot write {}: {error}; set --home or NANOCODE_HOME to a writable directory to keep them",
                path.display()
            );
            Ok(Some(build(false).install()?))
        }
        installed => Ok(Some(installed?)),
    }
}
#[cfg(unix)]
fn embedded(cli: &Cli) -> bool {
    matches!(&cli.command, Some(Command::Hand(args)) if args.own_processes)
        || nanocode_psh_embedded::embed().is_ok()
}
#[cfg(not(unix))]
const fn embedded(_: &Cli) -> bool {
    true
}
#[cfg(unix)]
const fn is_cua(cli: &Cli) -> bool {
    matches!(cli.command, Some(Command::Cua(_)))
}
#[cfg(not(unix))]
const fn is_cua(_: &Cli) -> bool {
    false
}
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn split_read_only_segments() {
    if nanocode_sys::entry::first_argument_is(c"exec") {
        nanocode_sys::entry::split_read_only_segments();
    } else {
        nanocode_sys::entry::split_read_only_segments_in_background();
    }
}
pub fn run() -> ExitCode {
    run_with(ModelClients::default())
}
pub fn run_with(clients: ModelClients) -> ExitCode {
    start::<false>(clients)
}
pub fn run_exec() -> ExitCode {
    start::<true>(ModelClients::default())
}
fn fast_command(cli: &Cli, clients: &ModelClients) -> Option<Result<ExitCode>> {
    match &cli.command {
        Some(Command::Default { words })
            if words.is_empty() && {
                let args = session_gateway(cli).unwrap_or_default();
                args.gateway.is_none() && !custom_endpoint::may_list_models(clients, &args)
            } =>
        {
            let home = match host::home_dir(cli.session.home.as_deref()) {
                Ok(home) => home,
                Err(error) => {
                    return Some(Err(format!(
                        "failed to resolve the home directory: {error}"
                    )
                    .into()));
                }
            };
            match defaults::show_local(&home, clients) {
                Ok(Some(report)) => {
                    print!("{report}");
                    Some(Ok(ExitCode::SUCCESS))
                }
                Ok(None) => None,
                Err(error) => Some(Err(error)),
            }
        }
        Some(Command::Sessions(args)) => {
            let mut args = args.clone();
            args.home = args.home.or_else(|| cli.session.home.clone());
            Some(
                nanocode_executor::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|error| format!("failed to start runtime: {error}").into())
                    .and_then(|rt| rt.block_on(list_sessions(args)))
                    .map(|()| ExitCode::SUCCESS),
            )
        }
        _ => None,
    }
}
fn start<const EXEC: bool>(clients: ModelClients) -> ExitCode {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    if nanocode_sys::entry::only_argument_in(nanocode_sys::entry::VERSION_ARGUMENTS) {
        let _ = nanocode_sys::entry::print(
            concat!("nanocode ", env!("CARGO_PKG_VERSION"), "\n").as_bytes(),
        );
        return ExitCode::SUCCESS;
    }
    if let Some(code) =
        nanocode_psh::serve_if_requested(|args| psh::run_with(args, SHELL_UTILITIES))
    {
        return code;
    }
    #[cfg(unix)]
    if let Some(code) = nanocode_process::read_outputs_if_requested() {
        return code;
    }
    if let Some(code) = offline::supervise_if_requested() {
        return code;
    }
    match start_inner::<EXEC>(clients) {
        Ok(status) => status,
        Err(error) => {
            eprintln!("nanocode: {error}");
            ExitCode::FAILURE
        }
    }
}
fn start_inner<const EXEC: bool>(clients: ModelClients) -> Result<ExitCode> {
    let entered = Instant::now();
    let cli = Cli::parse();
    if let Some(result) = fast_command(&cli, &clients) {
        return result;
    }
    let shell = nanocode_psh::shell();
    #[cfg(target_os = "linux")]
    if (cli.session.prompt.is_some()
        || matches!(&cli.command, Some(Command::Exec(args)) if args.prompt.is_some()))
        && let Err(error) = hide_arguments()
    {
        eprintln!("nanocode: the prompt stays visible in this process's arguments: {error}");
    }
    let parsed = entered.elapsed();
    let chosen = shell.map(nanocode_home::shell::choose);
    if !matches!(chosen, Ok(Ok(()))) || !embedded(&cli) {
        return Err(format!("failed to make psh the shell: {chosen:?}").into());
    }
    apply_cell_settings()?;
    let gateway = session_gateway(&cli);
    let endpoint = gateway.clone().unwrap_or_default();
    let auth_home = match &cli.command {
        Some(Command::Exec(args)) => args.auth_home.as_deref(),
        _ => None,
    };
    let clients = match auth_home {
        Some(home) => custom_endpoint::subscriptions(clients, &endpoint, home)?,
        None => custom_endpoint::apply(clients, &endpoint)?,
    };
    let (clients, mut closing) = match gateway.filter(|_| auth_home.is_none()) {
        Some(gateway) => tempo::apply(
            clients,
            &gateway,
            matches!(cli.command, Some(Command::Exec(_) | Command::Acp(_))),
        )?,
        None => (clients, None),
    };
    let home =
        cli_home(&cli).map_err(|error| format!("failed to resolve the home directory: {error}"))?;
    let clients = apply_mcp_config(clients, &home)?;
    let telemetry_started = Instant::now();
    let telemetry = install_telemetry(&cli, &home)
        .map_err(|error| format!("failed to start telemetry: {error}"))?;
    let startup = nanocode_trace::info_span!(
        target: "nanocode",
        "nc.startup",
        process.pid = std::process::id(),
        cli.duration_ms = parsed.as_secs_f64() * 1_000.0,
        telemetry.duration_ms = telemetry_started.elapsed().as_secs_f64() * 1_000.0,
        main_to_span.duration_ms = entered.elapsed().as_secs_f64() * 1_000.0,
        runtime.duration_ms = nanocode_trace::field::Empty
    );
    let one_shot = matches!(cli.command, Some(Command::Exec(_)));
    let runtime_started = Instant::now();
    let runtime = startup
        .in_scope(|| {
            if one_shot {
                nanocode_executor::Builder::new_current_thread()
                    .enable_all()
                    .build()
            } else {
                nanocode_executor::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
            }
        })
        .map_err(|error| format!("failed to start the async runtime: {error}"))?;
    startup.record(
        "runtime.duration_ms",
        runtime_started.elapsed().as_secs_f64() * 1_000.0,
    );
    drop(startup);
    let warming = matches!(
        cli.command,
        None | Some(Command::Exec(_) | Command::Resume { .. })
    )
    .then(|| clients.warming())
    .flatten();
    if one_shot {
        drop(nanocode::durability::drive_on(runtime.handle().clone()));
    }
    let paying = match closing.as_mut().and_then(tempo::Closing::take_start) {
        #[cfg(unix)]
        Some(start) => {
            nanocode_process::prepare_commands(start);
            None
        }
        paying => paying,
    };
    let drawn = matches!(cli.command, None | Some(Command::Resume { .. }));
    let threads = telemetry
        .as_ref()
        .map(nanocode_observability::ObservabilityGuard::exporter_threads);
    if !drawn && let Some(threads) = &threads {
        threads.start();
    }
    if warming.is_some() || paying.is_some() || (drawn && threads.is_some()) {
        nanocode_platform::spawn_on(runtime.handle(), async move {
            if drawn {
                app::FIRST_FRAME.wait().await;
            }
            if let Some(threads) = threads {
                threads.start();
            }
            if let Some(start) = paying {
                tempo::apart(start);
            }
            if let Some(warming) = warming {
                warming.await;
            }
        });
    }
    let outcome = runtime.block_on(async move {
        match cli.command {
            Some(Command::Exec(args)) => {
                return on_worker(exec::exec(Box::new(args.or(cli.session)), clients)).await;
            }
            _ if EXEC => Err("this executable runs only nanocode exec".into()),
            Some(Command::Acp(args)) => {
                return on_worker(acp::acp(Box::new(args.or(cli.session)), clients)).await;
            }
            Some(Command::Hand(args)) => hand(args).await,
            #[cfg(unix)]
            Some(Command::Cua(args)) => cua::cua(args).await,
            #[cfg(unix)]
            Some(Command::Update) => update::update().await,
            Some(Command::Setup(args)) => setup::setup(args).await,
            Some(Command::Login(args)) if args.opencode => opencode_login().await,
            Some(Command::Login(mut args)) => {
                args.google = args.google.or(cli.session.google);
                setup::login(args).await
            }
            Some(Command::Sessions(mut args)) => {
                args.home = args.home.or(cli.session.home);
                on_worker(list_sessions(args)).await
            }
            Some(Command::Log(args)) => on_worker(run_log(args, cli.session.home)).await,
            Some(Command::Models { all }) => print_models(&clients, all).await,
            Some(Command::Default { words }) => {
                let home = host::home_dir(cli.session.home.as_deref())?;
                defaults::command(words, clients, home).await
            }
            Some(Command::Resume { id }) => {
                let mut args = cli.session;
                args.resume = Some(id.unwrap_or_default());
                interactive(args, clients).await
            }
            None => interactive(cli.session, clients).await,
        }
        .map(|()| ExitCode::SUCCESS)
    });
    if let Some(closing) = closing {
        runtime.block_on(tempo::close(closing));
    }
    if one_shot {
        runtime.shutdown_background();
    } else {
        runtime.shutdown_timeout(Duration::from_secs(1));
    }
    drop(telemetry);
    outcome
}
async fn opencode_login() -> Result<()> {
    let login = opencode_console::DeviceLogin::start().await?;
    eprintln!(
        "{}\nCheck that it shows {}",
        login::browse("OpenCode sign-in", login.url()),
        login.user_code()
    );
    let path = login.complete().await?;
    eprintln!(
        "signed in to OpenCode; saved to {}; opencode-go/<model> now runs on your OpenCode Go subscription ('nanocode models' lists them)",
        path.display()
    );
    Ok(())
}
async fn on_worker<T: Send + 'static>(
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    nanocode_platform::spawn_task(work).await?
}
struct Prepared {
    host: Host,
    model: ModelSelection,
    route: Route,
    thinking: Thinking,
    tier: ServiceTier,
    home: PathBuf,
    runner_events: nanocode_sync::mpsc::UnboundedReceiver<nanocode::RunnerEvent>,
    tab_notice: Option<String>,
}
#[inline(never)]
fn prepare<'a>(
    args: &'a SessionArgs,
    clients: ModelClients,
    notify: &'a mut (dyn FnMut(&str) -> Result<()> + Send),
    headless: bool,
) -> nanocode_sync::future::BoxFuture<'a, Result<Prepared>> {
    Box::pin(async move {
        let workspace = match &args.workspace {
            Some(path) => std::fs::canonicalize(path)
                .map_err(|error| format!("workspace {}: {error}", path.display()))?,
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
        let requested_model = args.model.clone().or_else(|| saved_model.clone());
        let requested_harness = args.harness.or_else(|| {
            saved_harness.filter(|_| !clients.has_session_endpoint() && args.model.is_none())
        });
        let pi = requested_harness == Some(HarnessArg::Pi);
        let antigravity = match requested_harness {
            Some(h) => h == HarnessArg::Antigravity,
            None => {
                !clients.has_session_endpoint()
                    && requested_model
                        .as_deref()
                        .is_some_and(|m| m.starts_with("gemini-"))
            }
        };
        if !antigravity
            && !pi
            && requested_model
                .as_deref()
                .is_none_or(|m| clients.resolve(m).is_err())
        {
            clients.listed().await?;
        }
        let (route, model) = match (&requested_model, requested_harness) {
            (model, _) if pi => (
                Route::Native,
                nanocode::pi::PiHarness::selection(
                    model
                        .clone()
                        .unwrap_or_else(|| nanocode::pi::DEFAULT_MODEL.to_owned()),
                ),
            ),
            (model, _) if antigravity => (
                Route::Native,
                nanocode::antigravity::AntigravityHarness::selection(
                    model
                        .clone()
                        .unwrap_or_else(|| nanocode::antigravity::DEFAULT_MODEL.to_owned()),
                ),
            ),
            (Some(model), harness) => {
                let (route, model) =
                    clients.resolve(model).map_err(|error| match &saved_model {
                        Some(_) => format!(
                            "the default model saved in {}: {error}; change it with nc default",
                            defaults::path(&home).display()
                        )
                        .into(),
                        None => error,
                    })?;
                let model = match harness {
                    Some(h) if host::follows_harness(&clients, route, &model, &family(h)) => {
                        host::on_harness(&model, &family(h))
                    }
                    _ => model,
                };
                if let Some(h) = harness
                    && family(h) != model.family()
                {
                    return Err(host::harness_mismatch(route, &model, &family(h)).into());
                }
                (route, model)
            }
            (None, harness) => (
                Route::Native,
                clients.default_model(harness.map(family).as_ref())?,
            ),
        };
        clients.check_auth_model(route, &model)?;
        if let Some(gateway) = &gateway
            && route == Route::Native
        {
            gateway.check(&model)?;
        }
        let defaulted = requested_model.is_none()
            && requested_harness.is_none()
            && clients.codex_models().is_none();
        let capabilities = model.capabilities(nanocode::ModelTransport::Native);
        let saved_thinking = saved
            .thinking()?
            .filter(|&t| capabilities.supports_thinking(t));
        let saved_tier = saved
            .tier()?
            .filter(|&t| capabilities.supports_service_tier(t));
        let thinking = match (&args.thinking, saved_thinking) {
            (Some(value), _) => host::parse_thinking(value)?,
            (None, Some(thinking)) => thinking,
            (None, None) if defaulted && capabilities.supports_thinking(Thinking::Xhigh) => {
                Thinking::Xhigh
            }
            (None, None) => model.default_thinking(),
        };
        capabilities.check_thinking(thinking)?;
        let tier = match &args.tier {
            Some(value) => host::parse_tier(value)?,
            None => saved_tier.unwrap_or(ServiceTier::Standard),
        };
        capabilities.check_service_tier(tier)?;
        let clients = if route == Route::Offline {
            clients.offline(offline::ensure_ready(notify).await?)
        } else {
            clients
        };
        let (store, gates) = if args.ephemeral {
            (None, None)
        } else {
            let (store, gates) = host::open_gate_store(&home, &model, headless).await?;
            (Some(store), Some(gates))
        };
        nanocode::codex_tools::apply_patch::set_lenient_matching(args.lenient_patches);
        if let Some(ms) = args.min_wait_ms {
            nanocode_process::set_min_wait_ms(ms);
        }
        if let Some(secs) = args.time_limit {
            nanocode_process::set_time_limit(Duration::from_secs(secs));
        }
        let runner_configs = host::runner_configs(&args.remote)?;
        let tab_notice = runner_configs.tab.as_deref().map(host::tab_notice);
        if let Some(message) = &tab_notice {
            notify(message)?;
        }
        let mut hedge = hedge_policy(args)?;
        if route == Route::Offline && args.hedge_cap_percent.is_none() {
            hedge.cap_percent = 0;
        }
        let config = HostConfig {
            workspace,
            store,
            gates,
            subagents: match (args.no_subagents, args.subagents || route == Route::Offline) {
                (true, _) => host::Subagents::Off,
                (false, false) => host::Subagents::NativeModels,
                (false, true) => host::Subagents::AllModels,
            },
            runners: runner_configs.runners,
            runner_servers: runner_configs.servers,
            gateway,
            google: args.google.clone(),
            clients,
            headless,
            cyber_access_program: args.cyber_access_program.map(Into::into),
            context_window: args.context_window,
            max_output_tokens: args
                .max_output_tokens
                .map(u32::try_from)
                .transpose()
                .map_err(|error| format!("--max-output-tokens: {error}"))?,
            spend_cap: host::spend_cap(args.spend_cap.as_deref(), &model)?,
            compact_instructions: args.compact_instructions,
            codex_direct: match args.codex_orchestration {
                Some(cli::CodexOrchestrationArg::Direct) => true,
                Some(cli::CodexOrchestrationArg::CodeMode) => false,
                None => route == Route::Offline,
            },
            direct_tools: args
                .direct_tools
                .iter()
                .flat_map(|names| names.split(','))
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect(),
            codesign: !args.no_codesign,
            no_reasoning_replay: args.no_reasoning_replay,
            tool_output_token_limit: args
                .tool_output_token_limit
                .map(usize::try_from)
                .transpose()
                .map_err(|error| format!("--tool-output-token-limit: {error}"))?,
            lean_tool_arguments: args.lean_tool_arguments,
            working_state: working_state_policy(args)?,
            hedge,
        };
        let host = nanocode_trace::Instrument::instrument(
            Host::build(config, &model, thinking),
            nanocode_trace::info_span!(target: "nanocode", "nc.host.build"),
        )
        .await?;
        let mut runner_events = host.runtime.runner_events();
        let initialized = nanocode_trace::Instrument::instrument(
            host.runtime.initialize_runners(),
            nanocode_trace::info_span!(target: "nanocode", "nc.runners.initialize"),
        )
        .await;
        if let Err(error) = initialized {
            let mut failures = Vec::new();
            while let Ok(event) = runner_events.try_recv() {
                failures.extend(runner_failure(&event));
            }
            return Err(if failures.is_empty() {
                error.into()
            } else {
                failures.join("; ").into()
            });
        }
        if headless {
            for server in host.runtime.runner_servers() {
                notify(&host::listener_notice(&server))?;
            }
        }
        Ok(Prepared {
            host,
            model,
            route,
            thinking,
            tier,
            home,
            runner_events,
            tab_notice,
        })
    })
}
fn working_state_policy(
    args: &SessionArgs,
) -> Result<Option<nanocode::oai::session::working_state::WorkingStatePolicy>> {
    let Some(budget) = args.working_state_budget else {
        return match args.working_state_retain {
            Some(_) => Err("--working-state-retain needs --working-state-budget".into()),
            None => Ok(None),
        };
    };
    let retain = args.working_state_retain.unwrap_or(budget / 2);
    nanocode::oai::session::working_state::WorkingStatePolicy::new(budget, retain)
        .map(Some)
        .map_err(|error| format!("--working-state-budget: {error}").into())
}
fn hedge_policy(args: &SessionArgs) -> Result<nanocode::hedge::HedgePolicy> {
    let default = nanocode::hedge::HedgePolicy::DEFAULT;
    let cap_percent = match args.hedge_cap_percent {
        Some(p) => u8::try_from(p)
            .ok()
            .filter(|&p| p <= 100)
            .ok_or_else(|| format!("--hedge-cap-percent {p} is not between 0 and 100"))?,
        None => default.cap_percent,
    };
    let window = match args.hedge_window {
        Some(r) => usize::try_from(r)
            .ok()
            .and_then(std::num::NonZeroUsize::new)
            .ok_or_else(|| format!("--hedge-window {r} is not a positive request count"))?,
        None => default.window,
    };
    Ok(nanocode::hedge::HedgePolicy {
        cap_percent,
        floor: args
            .hedge_floor_ms
            .map_or(default.floor, Duration::from_millis),
        window,
        ..default
    })
}
fn runner_failure(event: &nanocode::RunnerEvent) -> Option<String> {
    match event {
        nanocode::RunnerEvent::Failed { name, error } => Some(format!("runner {name}: {error}")),
        nanocode::RunnerEvent::StatusChanged { .. } => None,
    }
}
fn family(harness: HarnessArg) -> nanocode::HarnessFamily {
    match harness {
        HarnessArg::Codex => nanocode::HarnessFamily::Codex,
        HarnessArg::Claude => nanocode::HarnessFamily::Claude,
        HarnessArg::Antigravity => nanocode::HarnessFamily::new(nanocode::antigravity::FAMILY),
        HarnessArg::Pi => nanocode::HarnessFamily::new(nanocode::pi::FAMILY),
        HarnessArg::Freehand => nanocode::HarnessFamily::new(nanocode::freehand::FAMILY),
    }
}
#[inline(never)]
fn interactive(
    mut args: SessionArgs,
    clients: ModelClients,
) -> nanocode_sync::future::LocalBoxFuture<'static, Result<()>> {
    Box::pin(async move {
        let name = naming::chosen_title(&args)?;
        let reload = match &args.reload_state {
            Some(path) => Some(app::reload::read(path).await?),
            None => None,
        };
        if let Some(state) = &reload {
            args.resume = if state.moved {
                Some(String::new())
            } else {
                state.session.clone()
            };
            args.prompt = None;
            args.continue_last = false;
            args.model = Some(Route::of(state.provider.as_deref())?.label(&state.model));
            args.harness = None;
            args.thinking = Some(state.thinking.to_string());
            args.tier = Some(state.tier.as_str().to_owned());
        }
        if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
            return Err("the interactive interface needs a terminal; use `nanocode exec <prompt>` for scripts".into());
        }
        let notifications = match args.notify {
            None | Some(NotifyArg::Auto) => nanocode_tui::terminal::Notifications::Auto,
            Some(NotifyArg::Osc9) => nanocode_tui::terminal::Notifications::Osc9,
            Some(NotifyArg::Osc777) => nanocode_tui::terminal::Notifications::Osc777,
            Some(NotifyArg::Bell) => nanocode_tui::terminal::Notifications::Bell,
            Some(NotifyArg::Off) => nanocode_tui::terminal::Notifications::Off,
        };
        let mut terminal = nanocode_tui::terminal::TerminalSession::enter(
            nanocode_tui::terminal::TerminalOptions {
                mouse_capture: !args.no_mouse,
                keyboard_enhancement: true,
                alternate_screen: !args.no_alt_screen,
                notifications,
            },
        )?;
        let prepared = prepare(
            &args,
            clients,
            &mut |message| {
                terminal.draw(|frame| {
                    Paragraph::new(message)
                        .wrap(Wrap::default())
                        .render(frame.area(), frame.buffer_mut());
                })?;
                Ok(())
            },
            false,
        )
        .await?;
        let (resume, pick_session) = match args.resume.as_deref() {
            Some("") => (None, true),
            Some(wanted) => (Some(resumed_session(&prepared.host, wanted).await?), false),
            None if args.continue_last => (Some(latest_session(&prepared.host).await?), false),
            None => (None, false),
        };
        if (resume.is_some() || pick_session) && prepared.host.config.store.is_none() {
            drop(terminal);
            return Err("--resume and --continue require durability; remove --ephemeral".into());
        }
        if reload.is_none()
            && let (Some(block), Some(session_id)) = (rex::current_block(), &resume)
            && let Some(window) = rex::focus_live_session(&block, session_id).await?
        {
            drop(terminal);
            writeln!(std::io::stdout().lock(), "focused Rex tab {window:?}")?;
            return Ok(());
        }
        let last_session = if resume.is_none() && !pick_session && reload.is_none() {
            slash::last_session(&prepared.host).await
        } else {
            slash::LastSession::NotChecked
        };
        let style = slash::style(&prepared.home).await?;
        app::run(
            app::Launch {
                host: prepared.host,
                model: prepared.model,
                route: prepared.route,
                thinking: prepared.thinking,
                tier: prepared.tier,
                resume,
                pick_session,
                name,
                prompt: args.prompt,
                history_path: (!args.ephemeral).then(|| prepared.home.join("history.jsonl")),
                home: prepared.home,
                thinking_override: args
                    .thinking
                    .as_deref()
                    .map(host::parse_thinking)
                    .transpose()?,
                tier_override: args.tier.as_deref().map(host::parse_tier).transpose()?,
                reload,
                reload_path: args.reload_state,
                runner_events: prepared.runner_events,
                tab_notice: prepared.tab_notice,
                last_session,
                style,
                vim: args.vim,
            },
            terminal,
        )
        .await
    })
}
#[inline(never)]
fn list_sessions(args: SessionsArgs) -> nanocode_sync::future::BoxFuture<'static, Result<()>> {
    Box::pin(async move {
        let home = host::home_dir(args.home.as_deref())?;
        let listing = host::open_gate_listing(&home, None).await?;
        let model = match &args.session {
            Some(id) => listing.summary(id).await?.map(|s| s.record.model),
            None => None,
        };
        let store = match model {
            Some(model) => {
                drop(listing);
                host::open_gate_listing(&home, Some(&model)).await?
            }
            None => listing,
        };
        if let Some(id) = &args.session {
            let transcript = store.load(id).await?.into_transcript()?;
            let printed = print_transcript(&transcript);
            store.flush().await?;
            return Ok(unless_closed(printed)?);
        }
        let workspace = std::env::current_dir()?;
        let limit = args.limit.map_or(Ok(sessions::PAGE), usize::try_from)?;
        let keep =
            |r: &nanocode::durability::SessionRecord| sessions::user_facing(r.lineage.origin);
        let mut page = if args.all {
            store.list_page(None, limit.saturating_add(1), keep).await?
        } else {
            store
                .newest_page(workspace.as_path(), limit.saturating_add(1), keep)
                .await?
        };
        let more = page.len() > limit;
        page.truncate(limit);
        let elsewhere =
            page.is_empty() && !args.all && !store.list_page(None, 1, keep).await?.is_empty();
        let live = rex::live_sessions().await.unwrap_or_else(|error| {
            let _ = writeln!(std::io::stderr().lock(), "nanocode: {error}");
            rex::LiveSessions::default()
        });
        let printed = print_sessions(&page, &live);
        if more && printed.is_ok() {
            eprintln!("nanocode: more sessions than the {limit} shown; --limit <n> lists more");
        }
        if elsewhere {
            eprintln!(
                "nanocode: no saved sessions in {}; nanocode sessions --all lists every workspace's",
                workspace.display()
            );
        }
        store.flush().await?;
        Ok(unless_closed(printed)?)
    })
}
#[inline(never)]
fn hand(args: HandArgs) -> nanocode_sync::future::BoxFuture<'static, Result<()>> {
    Box::pin(async move {
        use nanocode::hand::{Hand, HandEvent};
        let directory = match &args.directory {
            Some(path) => std::fs::canonicalize(path)?,
            None => std::env::current_dir()?,
        };
        let mut tools = nanocode::hand::tools(directory.clone())?.into_builder();
        if args.cua {
            let computer = nanocode_computer::ComputerTools::connect(
                nanocode_computer::ComputerConfig::detect()?,
            )
            .await?;
            for tool in computer.tools() {
                tools = tools.tool(tool);
            }
        }
        if let Some(after) = args.cell_yield_ms {
            tools = tools.cell_yield(Duration::from_millis(after));
        }
        let tools = tools.build()?;
        let name = match args.name {
            Some(name) => name,
            None => Hand::machine_name()?,
        };
        let mut hand = match (args.url, args.listen) {
            (Some(url), _) => Hand::connect(url, args.token, tools),
            (None, Some(address)) => Hand::listen(address, args.token, tools),
            (None, None) => return Err("pass the brain URL or --listen <ADDR>".into()),
        }
        .name(&name)
        .directory(directory.clone());
        if let Some(path) = &args.pricing {
            hand = hand.pricing(nanocode::hand::HandPricing::rules(
                &std::fs::read_to_string(path)?,
            )?);
        }
        if args.tools_only {
            hand = hand.tools_only();
        }
        eprintln!("nanocode hand {name} in {}", directory.display());
        if let Some(after) = args.cell_yield_ms {
            eprintln!(
                "hand: a cell whose call names no yield_time_ms yields after {after} ms; a brain that names none and gives up on an operation sooner takes the cell for lost: set the brain's cell yield instead"
            );
        }
        let run = hand.run(|event| match event {
            HandEvent::Connecting { endpoint } => eprintln!("hand: connecting {endpoint}"),
            HandEvent::Connected { endpoint, .. } => eprintln!("hand: connected to {endpoint}"),
            HandEvent::Listening { endpoint } => eprintln!("hand: listening {endpoint}"),
            HandEvent::BrainConnected { peer } => eprintln!("hand: brain connected from {peer}"),
            HandEvent::Disconnected { reason } => eprintln!("hand: disconnected ({reason})"),
            HandEvent::Retrying { delay } => eprintln!("hand: retrying in {}ms", delay.as_millis()),
            HandEvent::Revoked => eprintln!("hand: the brain disconnected this hand; stopping"),
            HandEvent::Replaced => {
                eprintln!("hand: another hand attached under this name; stopping")
            }
            other => eprintln!("hand: {other:?}"),
        });
        let mut run = std::pin::pin!(run);
        let outcome: Result<()> = nanocode_sync::select! {
            result = &mut run => result.map_err(Into::into),
            signal = nanocode_executor::signal::ctrl_c() => signal.map_err(Into::into),
            signal = terminated() => signal.map_err(Into::into),
        };
        let left = leave_reader();
        outcome?;
        left?;
        Ok(())
    })
}
#[cfg(all(target_os = "linux", target_env = "gnu"))]
static MODEL_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn model_call_started() {
    if (MODEL_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1).is_power_of_two() {
        nanocode_sys::entry::release_file_pages();
    }
}
async fn latest_session(host: &Host) -> Result<String> {
    let store = host
        .config
        .store
        .as_ref()
        .ok_or("--continue requires durability")?;
    store
        .brief_page(
            Some(host.config.workspace.as_path()),
            1,
            sessions::user_facing,
        )
        .await?
        .into_iter()
        .next()
        .map(|s| s.session_id)
        .ok_or_else(|| "no saved session for this workspace".into())
}
async fn resumed_session(host: &Host, wanted: &str) -> Result<String> {
    let store = host
        .config
        .store
        .as_ref()
        .ok_or("--resume requires durability; remove --ephemeral")?;
    let held = match &host.config.gates {
        Some(gates) => gates.holds(wanted).await?,
        None => store.resumable(wanted).await?.is_some(),
    };
    if held {
        return Ok(wanted.to_owned());
    }
    let name = wanted.trim().to_lowercase();
    let named = store
        .list_page(Some(host.config.workspace.as_path()), usize::MAX, |r| {
            sessions::user_facing(r.lineage.origin)
                && r.title
                    .as_deref()
                    .is_some_and(|t| t.trim().to_lowercase() == name)
        })
        .await?;
    match named.as_slice() {
        [session] => Ok(session.record.session_id.clone()),
        [] => Err(format!("no session in this workspace has the id or name {wanted:?}; `nc sessions --all` lists every workspace's sessions").into()),
        named => {
            let candidates: Vec<String> = named
                .iter()
                .map(|s| {
                    format!(
                        "{}  {:>8}  {}",
                        s.record.session_id,
                        sessions::age(s.record.updated_at_ms),
                        sessions::title(s)
                    )
                })
                .collect();
            Err(format!(
                "{} sessions in this workspace are named {wanted:?}; resume one by id:\n{}",
                named.len(),
                candidates.join("\n")
            )
            .into())
        }
    }
}
async fn unanswered(host: &Host, session: &str) -> bool {
    let Some(store) = host.config.store.as_ref() else {
        return false;
    };
    store.load(session).await.is_ok_and(|stored| {
        stored
            .into_transcript()
            .is_ok_and(|t| t.iter().all(|item| matches!(item, TranscriptItem::User(_))))
    })
}
async fn piped_prompt() -> Result<Option<String>> {
    use std::io::BufRead;
    if std::io::stdin().is_terminal() {
        return Ok(None);
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        let stdin = std::io::stdin();
        if nanocode_sys::unix::readable_now(stdin.as_fd())? && stdin.lock().fill_buf()?.is_empty() {
            return Ok(Some(String::new()));
        }
    }
    let (chunks, mut received) = nanocode_sync::mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("nanocode-stdin".to_owned())
        .spawn(move || {
            let mut stdin = std::io::stdin().lock();
            loop {
                let chunk = match stdin.fill_buf() {
                    Ok([]) => return,
                    Ok(bytes) => Ok(bytes.to_vec()),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => Err(error),
                };
                let length = chunk.as_ref().map_or(0, Vec::len);
                let failed = chunk.is_err();
                if chunks.send(chunk).is_err() || failed {
                    return;
                }
                stdin.consume(length);
            }
        })?;
    let mut chunk = nanocode_sync::select! {
        chunk = received.recv() => chunk,
        () = nanocode_platform::sleep(PIPED_PROMPT_WAIT) => {
            eprintln!(
                "nanocode: no stdin data received in {}s, proceeding without it; redirect stdin from /dev/null to skip the wait",
                PIPED_PROMPT_WAIT.as_secs()
            );
            return Ok(None);
        }
    };
    let mut bytes = Vec::new();
    while let Some(next) = chunk {
        bytes.extend_from_slice(&next?);
        if bytes.len() > PIPED_PROMPT_LIMIT {
            return Err(format!(
                "piped stdin input exceeds {} MiB; pass large content as a file path in the prompt instead",
                PIPED_PROMPT_LIMIT / (1024 * 1024)
            )
            .into());
        }
        chunk = received.recv().await;
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}
async fn escalation_model(
    host: &Host,
    name: &str,
    route: Route,
    session: &ModelSelection,
) -> Result<ModelSelection> {
    if host.config.clients.resolve(name).is_err() {
        host.config.clients.listed().await?;
    }
    let (escalated, model) = host.config.clients.resolve(name)?;
    let family = session.family();
    let model = if host::follows_harness(&host.config.clients, escalated, &model, &family) {
        host::on_harness(&model, &family)
    } else {
        model
    };
    if escalated != route || model.family() != session.family() {
        return Err(format!(
            "--escalate-model {} must share the route and harness of {}",
            escalated.label(&model),
            route.label(session)
        )
        .into());
    }
    host.config.clients.check_auth_model(route, &model)?;
    Ok(model)
}
struct Stall {
    after: u64,
    idle: u64,
    cancelled: bool,
}
impl Stall {
    fn cancels(&mut self, event: &nanocode::agent::events::AgentEvent) -> bool {
        use nanocode::agent::events::AgentEventKind;
        match event.kind {
            AgentEventKind::ToolCall => {
                let call: Value = serde_json::from_str(event.payload.get()).unwrap_or_default();
                if call.get("parent_call_id").is_some_and(|p| !p.is_null()) {
                    return false;
                }
                let tool = call.get("tool").and_then(Value::as_str).unwrap_or_default();
                let args = call
                    .get("arguments")
                    .map(ToString::to_string)
                    .unwrap_or_default();
                self.idle =
                    if EDIT_TOOLS.contains(&tool) || WRITE_MARKS.iter().any(|m| args.contains(m)) {
                        0
                    } else {
                        self.idle + 1
                    };
                false
            }
            AgentEventKind::ModelCallStarted if !self.cancelled && self.idle >= self.after => {
                self.cancelled = true;
                true
            }
            _ => false,
        }
    }
}
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn maybe_release_pages(event: &nanocode::agent::events::AgentEvent) {
    use nanocode::agent::events::AgentEventKind;
    use std::sync::atomic::{AtomicU64, Ordering};
    static MODEL_CALLS: AtomicU64 = AtomicU64::new(0);
    static NESTED_CALLS: AtomicU64 = AtomicU64::new(0);
    #[derive(Deserialize)]
    struct Call {
        parent_call_id: Option<serde::de::IgnoredAny>,
    }
    let counter = match event.kind {
        AgentEventKind::ModelCallStarted => &MODEL_CALLS,
        AgentEventKind::ToolCall
            if serde_json::from_str::<Call>(event.payload.get())
                .is_ok_and(|c| c.parent_call_id.is_some()) =>
        {
            &NESTED_CALLS
        }
        _ => return,
    };
    if (counter.fetch_add(1, Ordering::Relaxed) + 1).is_power_of_two() {
        nanocode_sys::entry::release_file_pages();
    }
}
async fn stream_turn(
    mut turn: nanocode::agent::Turn,
    answers: impl Write,
    terminal: bool,
    stall: Option<u64>,
    json: bool,
) -> Result<bool> {
    let mut printer = stream::Printer::new(std::io::BufWriter::new(answers), terminal);
    let control = turn.control();
    let mut stall = stall.map(|after| Stall {
        after,
        idle: 0,
        cancelled: false,
    });
    loop {
        let event = match turn.events.try_recv_timed() {
            Some(event) => event,
            None => {
                printer.flush()?;
                let Some(event) = turn.events.recv_timed().await else {
                    break;
                };
                event
            }
        };
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        maybe_release_pages(&event.event);
        if json {
            printer.json(&event.event)?;
        } else {
            printer.event(
                &event.event,
                event.delta.as_ref().map(SharedTextDelta::borrowed),
            )?;
        }
        if stall.as_mut().is_some_and(|s| s.cancels(&event.event)) {
            control.cancel().await?;
        }
    }
    let stalled = stall.is_some_and(|s| s.cancelled);
    match turn.await {
        Ok(_) if json => {
            printer.flush()?;
            Ok(false)
        }
        Ok(result) => {
            printer.finish(result.final_message())?;
            Ok(false)
        }
        Err(nanocode::NanocodeError::TurnCancelled) if stalled => {
            printer.flush()?;
            Ok(true)
        }
        Err(error) => Err(error.into()),
    }
}
async fn run_log(args: LogArgs, fallback_home: Option<PathBuf>) -> Result<()> {
    match args.command {
        LogCommand::Dump(mut dump) => {
            let _ = dump.jsonl;
            dump.home = dump.home.or(fallback_home);
            let home = host::home_dir(dump.home.as_deref())?;
            let options = nanocode_store_sqlite::resolve_db_and_session(
                &home,
                dump.target.as_deref(),
                dump.session,
            );
            let mut out = std::io::BufWriter::new(std::io::stdout());
            nanocode_store_sqlite::dump_jsonl(&options, &mut out).await?;
            Ok(())
        }
    }
}
fn print_transcript(transcript: &[TranscriptItem]) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    for item in transcript {
        match item {
            TranscriptItem::User(text) => writeln!(out, "## user\n{text}\n")?,
            TranscriptItem::Assistant(text) => writeln!(out, "## assistant\n{text}\n")?,
            _ => {}
        }
    }
    out.flush()
}
fn print_sessions(
    page: &[nanocode::durability::SessionSummary],
    live: &rex::LiveSessions,
) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    for session in page {
        let r = &session.record;
        write!(
            out,
            "{}  {:>8}  {:<20}  {}",
            r.session_id,
            sessions::age(r.updated_at_ms),
            sessions::model(r),
            sessions::title(session)
        )?;
        for window in live.windows(&r.session_id) {
            write!(out, " · Rex tab {window:?}")?;
        }
        writeln!(out)?;
    }
    out.flush()
}
fn unless_closed(printed: std::io::Result<()>) -> std::io::Result<()> {
    match printed {
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        printed => printed,
    }
}
async fn print_models(clients: &ModelClients, all: bool) -> Result<()> {
    let listed = clients.listed().await;
    let mut groups = models::catalog(clients);
    if all && let Some(tempo) = clients.tempo_models() {
        tempo.load().await;
        groups.extend(models::tempo_catalog(tempo));
    }
    let width = groups
        .iter()
        .flat_map(|g| &g.models)
        .map(|(route, model, _)| route.label(model).chars().count())
        .max()
        .unwrap_or_default();
    let mut out = std::io::stdout().lock();
    let printed = groups.iter().try_for_each(|group| {
        writeln!(out, "{}", group.title)?;
        if let Some(note) = &group.note {
            writeln!(out, "  {note}")?;
        }
        for (route, model, about) in &group.models {
            let cap = model.capabilities(nanocode::ModelTransport::Native);
            let thinking = cap
                .thinking()
                .map(Thinking::as_str)
                .collect::<Vec<_>>()
                .join("/");
            let features = models::features(model);
            let detail = [features.as_str(), about.as_deref().unwrap_or_default()]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            writeln!(
                out,
                "  {:<width$} thinking {:<30} default {:<7} {}",
                route.label(model),
                thinking,
                cap.default_thinking().as_str(),
                detail
            )?;
        }
        Ok(())
    });
    unless_closed(printed.and_then(|()| {
        if !all && clients.tempo_models().is_some() {
            writeln!(
                out,
                "Run 'nanocode models --all' to include paid Tempo models."
            )?;
        }
        out.flush()
    }))?;
    listed
}
#[cfg(unix)]
async fn terminated() -> std::io::Result<()> {
    nanocode_executor::signal::unix::signal(
        nanocode_executor::signal::unix::SignalKind::terminate(),
    )?
    .recv()
    .await;
    Ok(())
}
#[cfg(not(unix))]
async fn terminated() -> std::io::Result<()> {
    std::future::pending().await
}
#[cfg(unix)]
fn leave_reader() -> std::io::Result<()> {
    if leave_commands()? {
        eprintln!(
            "hand: ended; what its commands left running is read by a process of its own until it ends"
        );
    }
    Ok(())
}
#[cfg(not(unix))]
const fn leave_reader() -> std::io::Result<()> {
    Ok(())
}
#[cfg(unix)]
pub(crate) fn leave_commands() -> std::io::Result<bool> {
    let (program, arguments) = nanocode_psh::program()?;
    let mut command = std::process::Command::new(program);
    command.args(arguments);
    nanocode_process::leave_reader(command)
}
#[cfg(not(unix))]
pub(crate) const fn leave_commands() -> std::io::Result<bool> {
    Ok(false)
}
