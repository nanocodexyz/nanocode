use std::{
    ffi::OsString,
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use nanocode_code_mode::embedded::HostFuture;
use nanocode_home::SessionEnvironment;
use nanocode_process::ShellSessions;
use nanocode_process_contracts::{
    MAX_EXEC_YIELD_MS, MAX_POLL_YIELD_MS, ProcessExecutors, ShellExecutor,
};
use nanocode_tool_host::{
    CodeModeToolPolicy, ToolSource, ToolsBuilder,
    workspace_runtime::{WorkspaceExecutor, WorkspaceToolFactory},
};

use super::{
    StandardTool, Tool, ToolContext, ToolInput, ToolOutput,
    apply_patch::{ApplyPatchHandler, Patches},
    code_mode_policy::standard_tool_policy,
    jobs::{JobHandler, JobTool},
    shell::{ExecCommandHandler, WriteStdinHandler},
    view_image::ViewImageHandler,
};

pub struct WorkspaceToolRuntime {
    tools: Vec<Arc<dyn Tool>>,
    workspace: PathBuf,
    sessions: Arc<dyn ShellExecutor>,
}

#[derive(Clone)]
pub struct WorkspaceTools {
    pub(crate) source: nanocode_tool_host::WorkspaceTools,
}

impl fmt::Debug for WorkspaceTools {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkspaceTools")
            .field("root", &self.root())
            .finish()
    }
}

impl WorkspaceTools {
    #[must_use]
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self::from_factory(workspace, WorkspaceFactory::Local { jobs: false })
    }

    #[must_use]
    pub fn with_jobs(workspace: impl Into<PathBuf>) -> Self {
        Self::from_factory(workspace, WorkspaceFactory::Local { jobs: true })
    }

    pub fn with_process_executors(
        workspace: impl Into<PathBuf>,
        executors: Arc<dyn ProcessExecutors>,
    ) -> Self {
        Self::from_factory(workspace, WorkspaceFactory::Configured(executors))
    }

    fn from_factory(workspace: impl Into<PathBuf>, factory: WorkspaceFactory) -> Self {
        Self {
            source: nanocode_tool_host::WorkspaceTools::with_factory(workspace, factory),
        }
    }

    pub fn into_source(self) -> nanocode_tool_host::WorkspaceTools {
        self.source
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        self.source.root()
    }
}

impl ToolSource for WorkspaceTools {
    fn install(self, builder: ToolsBuilder) -> ToolsBuilder {
        builder.add(self.source)
    }
}

enum WorkspaceFactory {
    Local { jobs: bool },
    Configured(Arc<dyn ProcessExecutors>),
}

impl WorkspaceToolFactory for WorkspaceFactory {
    fn create(
        &self,
        root: PathBuf,
        environment: Vec<(OsString, OsString)>,
        max_wire_bytes: Option<u64>,
    ) -> Arc<dyn WorkspaceExecutor> {
        let (sessions, jobs): (Arc<dyn ShellExecutor>, bool) = match self {
            Self::Local { jobs } => (
                Arc::new(ShellSessions::with_environment(Arc::new(environment))),
                *jobs,
            ),
            Self::Configured(executors) => (executors.shell(environment), true),
        };
        let rt = WorkspaceToolRuntime::with_executor(root, max_wire_bytes, sessions);
        Arc::new(if jobs { rt.with_job_tools() } else { rt })
    }

    fn code_mode_policy(&self) -> Option<Arc<dyn CodeModeToolPolicy>> {
        Some(standard_tool_policy())
    }
}

impl WorkspaceExecutor for WorkspaceToolRuntime {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools.clone()
    }

    fn timeout_ms(&self, name: &str) -> Option<u64> {
        if name == StandardTool::ExecCommand.name() {
            Some(MAX_EXEC_YIELD_MS + 10_000)
        } else if name == StandardTool::WriteStdin.name() || JobTool::named(name).is_some() {
            Some(MAX_POLL_YIELD_MS + 10_000)
        } else {
            None
        }
    }

    fn cancel<'a>(&'a self) -> HostFuture<'a, ()> {
        Box::pin(self.sessions.terminate_all())
    }
}

impl WorkspaceToolRuntime {
    #[must_use]
    pub fn new(workspace: PathBuf, session: &SessionEnvironment) -> Self {
        Self::with_limit(workspace, None, session.os_variables())
    }

    #[doc(hidden)]
    #[must_use]
    pub fn with_view_image_wire_limit(workspace: PathBuf, max_wire_bytes: u64) -> Self {
        Self::with_limit(workspace, Some(max_wire_bytes), Vec::new())
    }

    #[doc(hidden)]
    #[must_use]
    pub fn with_environment_and_view_image_wire_limit(
        workspace: PathBuf,
        max_wire_bytes: u64,
        environment: Vec<(OsString, OsString)>,
    ) -> Self {
        Self::with_limit(workspace, Some(max_wire_bytes), environment)
    }

    fn with_limit(
        workspace: PathBuf,
        max_wire_bytes: Option<u64>,
        environment: Vec<(OsString, OsString)>,
    ) -> Self {
        Self::with_executor(
            workspace,
            max_wire_bytes,
            Arc::new(ShellSessions::with_environment(Arc::new(environment))),
        )
    }

    pub fn with_executor(
        workspace: PathBuf,
        max_wire_bytes: Option<u64>,
        sessions: Arc<dyn ShellExecutor>,
    ) -> Self {
        let tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(ApplyPatchHandler::local(workspace.clone())),
            Arc::new(ExecCommandHandler::new(
                workspace.clone(),
                Arc::clone(&sessions),
                Patches::Local,
            )),
            Arc::new(ViewImageHandler::local(workspace.clone(), max_wire_bytes)),
            Arc::new(WriteStdinHandler::new(Arc::clone(&sessions))),
        ];
        Self {
            tools,
            workspace,
            sessions,
        }
    }

    #[must_use]
    pub fn with_job_tools(mut self) -> Self {
        self.tools.truncate(4);
        self.tools.extend(
            JobHandler::all(&self.workspace, &self.sessions)
                .into_iter()
                .map(|job| job as Arc<dyn Tool>),
        );
        self
    }

    pub async fn execute_tool(
        &self,
        name: &str,
        input: ToolInput,
        context: ToolContext<'_>,
    ) -> ToolOutput {
        let Some(handler) = self.tools.iter().find(|t| t.definition().name() == name) else {
            return ToolOutput::error(format!("unknown workspace tool `{name}`"));
        };
        handler
            .execute(input, context)
            .await
            .unwrap_or_else(|e| ToolOutput::error(e.to_string()))
    }

    #[must_use]
    pub fn control(&self) -> WorkspaceToolRuntimeControl {
        WorkspaceToolRuntimeControl {
            sessions: Arc::clone(&self.sessions),
        }
    }
}

pub struct WorkspaceToolRuntimeControl {
    sessions: Arc<dyn ShellExecutor>,
}

impl WorkspaceToolRuntimeControl {
    pub async fn cancel(&self) {
        self.sessions.terminate_all().await;
    }
}
