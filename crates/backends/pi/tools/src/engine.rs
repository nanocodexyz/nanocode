use crate::read::ReadOutput;
use nanocode_process_contracts::{FileHost, SessionEnvironment, ShellExecutor};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolRunOutput {
    Text(String),
    Image {
        text: String,
        mime: &'static str,
        data_base64: String,
    },
    Pdf {
        text: String,
        data_base64: String,
        filename: Option<String>,
    },
}

#[derive(Clone)]
pub struct Engine {
    shell: Arc<dyn ShellExecutor>,
    files: Arc<dyn FileHost>,
    workspace: PathBuf,
}

impl Engine {
    pub fn new(
        shell: Arc<dyn ShellExecutor>,
        files: Arc<dyn FileHost>,
        workspace: PathBuf,
    ) -> Self {
        Self {
            shell,
            files,
            workspace,
        }
    }

    pub const fn workspace(&self) -> &PathBuf {
        &self.workspace
    }

    pub async fn run(
        &self,
        env: Option<&SessionEnvironment>,
        caller: &str,
        name: &str,
        args: &Value,
    ) -> Result<ToolRunOutput, String> {
        let (f, w) = (self.files.as_ref(), &self.workspace);
        match name {
            "read" => Ok(match crate::read::run(f, w, args).await? {
                ReadOutput::Text(t) => ToolRunOutput::Text(t),
                ReadOutput::Image {
                    text,
                    mime,
                    data_base64,
                } => ToolRunOutput::Image {
                    text,
                    mime,
                    data_base64,
                },
                ReadOutput::Pdf {
                    text,
                    data_base64,
                    filename,
                } => ToolRunOutput::Pdf {
                    text,
                    data_base64,
                    filename,
                },
            }),
            "write" => crate::write::run(f, w, args).await.map(ToolRunOutput::Text),
            "edit" => crate::edit::run(f, w, args).await.map(ToolRunOutput::Text),
            "bash" => crate::bash::run(self.shell.as_ref(), f, w, env, caller, args)
                .await
                .map(ToolRunOutput::Text),
            other => Err(format!("Unknown Pi tool: {other}")),
        }
    }
}
