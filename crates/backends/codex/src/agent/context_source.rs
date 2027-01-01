#[cfg(not(target_family = "wasm"))]
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::Result;

#[derive(Clone)]
pub struct ExecutionEnvironment {
    pub(crate) current_date: Arc<dyn Fn() -> String + Send + Sync>,
    pub(crate) timezone: Arc<str>,
    pub(crate) project_instructions: Option<Arc<str>>,
    pub(crate) working_directory: Option<Arc<str>>,
    pub(crate) shell: Option<Arc<str>>,
}

impl ExecutionEnvironment {
    #[must_use]
    pub fn new(current_date: impl Into<Arc<str>>, timezone: impl Into<Arc<str>>) -> Self {
        let current_date: Arc<str> = current_date.into();
        Self::dated(timezone, move || current_date.to_string())
    }

    #[must_use]
    pub fn dated(
        timezone: impl Into<Arc<str>>,
        current_date: impl Fn() -> String + Send + Sync + 'static,
    ) -> Self {
        Self {
            current_date: Arc::new(current_date),
            timezone: timezone.into(),
            project_instructions: None,
            working_directory: None,
            shell: None,
        }
    }

    #[must_use]
    pub fn project_instructions(mut self, instructions: impl Into<Arc<str>>) -> Self {
        self.project_instructions = Some(instructions.into());
        self
    }

    #[must_use]
    pub fn working_directory(mut self, working_directory: impl Into<Arc<str>>) -> Self {
        self.working_directory = Some(working_directory.into());
        self
    }

    #[must_use]
    pub fn shell(mut self, shell: impl Into<Arc<str>>) -> Self {
        self.shell = Some(shell.into());
        self
    }

    pub(crate) fn current_date(&self) -> String {
        (self.current_date)()
    }
}

impl std::fmt::Debug for ExecutionEnvironment {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExecutionEnvironment")
            .field("current_date", &self.current_date())
            .field("timezone", &self.timezone)
            .field("project_instructions", &self.project_instructions)
            .field("working_directory", &self.working_directory)
            .field("shell", &self.shell)
            .finish()
    }
}

#[derive(Clone, Default)]
pub(super) struct ContextSourceConfig {
    #[cfg(not(target_family = "wasm"))]
    nanocode_home: Option<PathBuf>,
    execution_environment: Option<ExecutionEnvironment>,
}

impl ContextSourceConfig {
    #[cfg(not(target_family = "wasm"))]
    pub(super) fn set_nanocode_home(&mut self, nanocode_home: PathBuf) {
        self.nanocode_home = Some(nanocode_home);
    }

    pub(super) fn set_execution_environment(&mut self, environment: ExecutionEnvironment) {
        self.execution_environment = Some(environment);
    }

    pub(super) const fn execution_environment(&self) -> Option<&ExecutionEnvironment> {
        self.execution_environment.as_ref()
    }

    pub(super) fn build(&self) -> ContextSource {
        ContextSource {
            working_directory: None,
            #[cfg(not(target_family = "wasm"))]
            global_instructions: load_global_instructions(self.nanocode_home.as_deref()),
            execution_environment: self.execution_environment.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ContextSource {
    working_directory: Option<Arc<str>>,
    #[cfg(not(target_family = "wasm"))]
    global_instructions: Option<Arc<str>>,
    execution_environment: Option<ExecutionEnvironment>,
}

impl ContextSource {
    pub(crate) fn place(&mut self, directory: Arc<str>) {
        let environment = self.execution_environment.take().unwrap_or_else(|| {
            let environment = crate::model::context::detected_execution_environment();
            #[cfg(not(target_family = "wasm"))]
            if let Some(instructions) = load_instructions(Path::new(directory.as_ref()), None) {
                return environment.project_instructions(instructions);
            }
            environment
        });
        self.execution_environment = Some(environment.working_directory(Arc::clone(&directory)));
        self.working_directory = Some(directory);
    }

    pub(crate) fn working_directory(&self) -> Option<&str> {
        self.working_directory.as_deref()
    }

    pub(crate) fn resolve_workspace(&self, requested: Option<&str>) -> Result<String> {
        #[cfg(target_family = "wasm")]
        {
            Ok(requested.unwrap_or(".").to_owned())
        }
        #[cfg(not(target_family = "wasm"))]
        {
            if self.execution_environment.is_some() {
                return Ok(requested.unwrap_or(".").to_owned());
            }
            let requested = PathBuf::from(requested.unwrap_or("."));
            let resolved = std::fs::canonicalize(&requested).map_err(|source| {
                crate::NanocodeError::ResolveWorkspace {
                    path: requested,
                    source,
                }
            })?;
            if !resolved.is_dir() {
                return Err(crate::NanocodeError::WorkspaceNotDirectory { path: resolved });
            }
            resolved.into_os_string().into_string().map_err(|path| {
                crate::NanocodeError::WorkspaceNotUtf8 {
                    path: PathBuf::from(path),
                }
            })
        }
    }

    pub(crate) fn project_instructions(&self, workspace: &str) -> Option<String> {
        #[cfg(target_family = "wasm")]
        {
            let _ = workspace;
            self.execution_environment
                .as_ref()?
                .project_instructions
                .as_deref()
                .map(str::to_owned)
        }
        #[cfg(not(target_family = "wasm"))]
        if let Some(environment) = &self.execution_environment {
            nanocode_home::combine_instructions(
                self.global_instructions.as_deref(),
                environment.project_instructions.as_deref(),
            )
        } else {
            load_instructions(Path::new(workspace), self.global_instructions.as_deref())
        }
    }

    pub(crate) fn global_instructions(&self) -> Option<Arc<str>> {
        #[cfg(not(target_family = "wasm"))]
        {
            self.global_instructions.clone()
        }
        #[cfg(target_family = "wasm")]
        {
            None
        }
    }

    pub(crate) const fn execution_environment(&self) -> Option<&ExecutionEnvironment> {
        self.execution_environment.as_ref()
    }

    #[cfg(not(target_family = "wasm"))]
    pub(crate) fn with_fallback_global(mut self, fallback: Option<Arc<str>>) -> Self {
        if self.global_instructions.is_none() {
            self.global_instructions = fallback;
        }
        self
    }

    #[cfg(target_family = "wasm")]
    pub(crate) fn with_fallback_global(self, _fallback: Option<Arc<str>>) -> Self {
        self
    }
}

#[cfg(not(target_family = "wasm"))]
fn load_global_instructions(nanocode_home: Option<&Path>) -> Option<Arc<str>> {
    let global = nanocode_home::global_instructions_cached(nanocode_home?);
    report_diagnostics(&global.diagnostics);
    global.combined().map(Arc::from)
}

#[cfg(not(target_family = "wasm"))]
fn load_instructions(workspace: &Path, global_instructions: Option<&str>) -> Option<String> {
    let project = nanocode_home::project_instructions_cached(workspace);
    report_diagnostics(&project.diagnostics);
    nanocode_home::combine_instructions(global_instructions, project.combined().as_deref())
}

#[cfg(not(target_family = "wasm"))]
fn report_diagnostics(diagnostics: &[nanocode_home::Diagnostic]) {
    for diagnostic in diagnostics {
        if matches!(diagnostic.level, nanocode_home::Level::Warning) {
            nanocode_trace::warn!(
                path = %diagnostic.path.display(),
                message = %diagnostic.message,
                "instruction file skipped"
            );
        }
    }
}
