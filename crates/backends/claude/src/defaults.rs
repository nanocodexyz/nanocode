use crate::claude_tools::ToolSurface;
use nanocode_agent_core::{AgentHandle, NanocodeError, Origin, Result};
use nanocode_tool_host::{Tool, Tools};
use nanocode_tools::ToolCollection as _;
use std::{path::PathBuf, sync::Arc};
pub fn install_default_tools(
    workspace: PathBuf,
    handle: &AgentHandle,
    selected: Option<Tools>,
    additive: Vec<Arc<dyn Tool>>,
) -> Result<crate::ClaudeTools> {
    install_default_tools_with_process_routes(workspace, handle, selected, additive, None)
}
pub fn install_default_tools_with_process_routes(
    workspace: PathBuf,
    handle: &AgentHandle,
    selected: Option<Tools>,
    additive: Vec<Arc<dyn Tool>>,
    process_routes: Option<Arc<dyn nanocode_tool_host::attachment::ProcessRouteStore>>,
) -> Result<crate::ClaudeTools> {
    install_default_tools_with_runner_pool(
        workspace,
        handle,
        selected,
        additive,
        process_routes,
        None,
    )
}
pub fn runner_tools(workspace: PathBuf) -> Result<Tools> {
    runner_tools_with_executor(workspace, Arc::new(nanocode_process::NativeForeground))
}
fn build_file_selection(
    files: std::result::Result<crate::tools::ClaudeWorkspaceFiles, String>,
    kind: &str,
    root: PathBuf,
    cwd: Arc<nanocode_sync::Atom<PathBuf>>,
    session: Option<nanocode_home::SessionEnvironment>,
    jobs: Arc<crate::claude_bash::Jobs>,
    executor: Arc<dyn nanocode_process_contracts::ForegroundExecutor>,
) -> Result<Tools> {
    let files = files.map_err(|error| {
        NanocodeError::InvalidRequest(format!(
            "Claude file tools require the {kind} {}: {error}",
            root.display()
        ))
    })?;
    crate::claude_files::selection(&Arc::new(files), root, cwd, session, jobs, executor)
        .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))
}
pub fn runner_tools_with_executor(
    workspace: PathBuf,
    executor: Arc<dyn nanocode_process_contracts::ForegroundExecutor>,
) -> Result<Tools> {
    let files = crate::tools::ClaudeWorkspaceFiles::new(&workspace);
    let cwd = Arc::new(nanocode_sync::Atom::new(workspace.clone()));
    build_file_selection(
        files,
        "runner workspace",
        workspace,
        cwd,
        None,
        Arc::default(),
        executor,
    )
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HandFiles {
    #[default]
    Machine,
    Confined,
}
pub fn hand_tools(directory: PathBuf) -> Result<Tools> {
    hand_tools_with(directory, HandFiles::Machine)
}
pub fn hand_tools_with(directory: PathBuf, files: HandFiles) -> Result<Tools> {
    let files = match files {
        HandFiles::Machine => crate::tools::ClaudeWorkspaceFiles::machine(&directory),
        HandFiles::Confined => crate::tools::ClaudeWorkspaceFiles::confined(&directory),
    };
    let cwd = Arc::new(nanocode_sync::Atom::new(directory.clone()));
    build_file_selection(
        files,
        "hand directory",
        directory,
        cwd,
        None,
        Arc::default(),
        Arc::new(nanocode_process::NativeForeground),
    )
}
pub fn install_default_tools_with_runner_pool(
    workspace: PathBuf,
    handle: &AgentHandle,
    selected: Option<Tools>,
    additive: Vec<Arc<dyn Tool>>,
    process_routes: Option<Arc<dyn nanocode_tool_host::attachment::ProcessRouteStore>>,
    runner_pool: Option<nanocode_tool_host::attachment::RunnerRouting>,
) -> Result<crate::ClaudeTools> {
    install_default_tools_with_executor(
        workspace,
        handle,
        selected,
        additive,
        process_routes,
        runner_pool,
        Arc::new(nanocode_process::NativeForeground),
    )
}
pub fn install_default_tools_with_executor(
    workspace: PathBuf,
    handle: &AgentHandle,
    selected: Option<Tools>,
    additive: Vec<Arc<dyn Tool>>,
    process_routes: Option<Arc<dyn nanocode_tool_host::attachment::ProcessRouteStore>>,
    runner_pool: Option<nanocode_tool_host::attachment::RunnerRouting>,
    executor: Arc<dyn nanocode_process_contracts::ForegroundExecutor>,
) -> Result<crate::ClaudeTools> {
    install_default_tools_with_providers(
        workspace,
        handle,
        selected,
        Ok,
        additive,
        process_routes,
        runner_pool,
        executor,
        &[],
        crate::claude_tools::InstallMode::default(),
        ToolSurface::CodeMode,
    )
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn install_default_tools_with_providers(
    workspace: PathBuf,
    handle: &AgentHandle,
    selected: Option<Tools>,
    prepare: impl FnOnce(Tools) -> Result<Tools>,
    additive: Vec<Arc<dyn Tool>>,
    process_routes: Option<Arc<dyn nanocode_tool_host::attachment::ProcessRouteStore>>,
    runner_pool: Option<nanocode_tool_host::attachment::RunnerRouting>,
    executor: Arc<dyn nanocode_process_contracts::ForegroundExecutor>,
    providers: &[Arc<dyn nanocode_tool_host::runtime::DynamicToolProvider>],
    mode: crate::claude_tools::InstallMode,
    surface: ToolSurface,
) -> Result<crate::ClaudeTools> {
    let jobs = Arc::new(crate::claude_bash::Jobs::with_subagents(&additive));
    let mut cwd = None;
    let selected = prepare(match selected {
        Some(tools) => tools,
        None => {
            let current = Arc::new(nanocode_sync::Atom::new(workspace.clone()));
            cwd = Some(Arc::clone(&current));
            build_file_selection(
                crate::tools::ClaudeWorkspaceFiles::new(&workspace),
                "runtime workspace",
                workspace.clone(),
                current,
                Some(handle.session_environment()),
                jobs.clone(),
                executor,
            )?
        }
    })?;
    let selected = if selected.has_code_mode_host() {
        selected
    } else {
        let mut selected = selected;
        if let Some(store) = process_routes {
            selected = selected.with_default_process_route_store(store);
        }
        if let Some(pool) = runner_pool {
            selected = selected.with_runner_pool(pool);
        }
        selected
    };
    let selected = providers
        .iter()
        .fold(surface.configure_tools(selected), |builder, provider| {
            builder.shared_provider(provider.clone())
        })
        .build()
        .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))?
        .add_shared_tools(additive)?;
    let remote_host = selected.has_code_mode_host();
    let delivery = match (
        handle.origin() == Origin::Subagent,
        mode.headless,
        surface != ToolSurface::CodeMode,
    ) {
        (true, _, _) => crate::claude_bash::Delivery::EndsWithTurn,
        (false, true, true) => crate::claude_bash::Delivery::Merged,
        (false, true, false) => crate::claude_bash::Delivery::Held,
        (false, false, _) => crate::claude_bash::Delivery::Prompted,
    };
    let (bound, reaped, held) = (jobs.clone(), jobs.clone(), jobs.clone());
    let mut tools = crate::claude_tools::install(
        &selected,
        workspace,
        handle,
        crate::claude_tools::InstallMode {
            headless: mode.headless && remote_host,
            host_reinvokes_root: mode.host_reinvokes_root,
        },
    )?
    .adapter_shutdown(move || {
        let jobs = jobs.clone();
        async move { jobs.shutdown().await }
    })
    .agent_bound(move |agent, steer| bound.bind(agent, steer, delivery));
    if let Some(cwd) = cwd {
        tools = tools.working_directory(cwd);
    }
    if !remote_host {
        match delivery {
            crate::claude_bash::Delivery::Held => {
                tools = tools.turn_hold(move |steered| held.hold(steered))
            }
            crate::claude_bash::Delivery::Merged => {
                let merged = held.clone();
                tools = tools
                    .turn_hold(move |steered| held.hold(steered))
                    .round_notices(move || {
                        merged
                            .round_notices()
                            .iter()
                            .map(|n| crate::notification::round_notice(n))
                            .collect()
                    });
            }
            _ => {}
        }
    }
    Ok(
        if !matches!(delivery, crate::claude_bash::Delivery::Prompted) {
            tools.adapter_cleanup(move || {
                let jobs = reaped.clone();
                async move {
                    jobs.reap();
                }
            })
        } else {
            tools
        },
    )
}
