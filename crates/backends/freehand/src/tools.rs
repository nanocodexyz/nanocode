use crate::prompts::BASH;
use nanocode_process_contracts::{
    ExecCommand, FileHost, OutputUnit, SessionEnvironment, ShellExecutor, WriteStdin,
};
use nanocode_tool_contracts::{
    Tool, ToolCallFuture, ToolContext, ToolDefinition, ToolInput, ToolOutput, ToolResult,
};
use nanocode_tool_host::{Tools, ToolsBuildError};
use serde::Deserialize;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

pub const HAND_TOOLS: [&str; 1] = [BASH];
const POLL_WINDOW_MS: u64 = 10_000;
const DESCRIPTION: &str = "Run a shell script in the workspace. Returns its combined stdout and stderr, and an error naming the exit code when that is not 0. The script is killed after timeout seconds when one is given.";

#[derive(Clone)]
struct ShellTool {
    shell: Arc<dyn ShellExecutor>,
    workspace: PathBuf,
}

#[derive(Deserialize)]
struct Arguments {
    command: String,
    #[serde(default)]
    timeout: Option<u64>,
}

impl Tool for ShellTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::function(
            BASH,
            DESCRIPTION,
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell script to run" },
                    "timeout": { "type": "number", "description": "Timeout in seconds" }
                },
                "required": ["command"]
            }),
        )
    }

    fn execute<'a, 'b, 'c>(
        &'a self,
        input: ToolInput,
        ctx: ToolContext<'b>,
    ) -> ToolCallFuture<'c, ToolResult>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        Box::pin(async move {
            let args: Arguments = input.decode_json()?;
            let caller = ctx.session_id();
            let env = SessionEnvironment::new(caller, ctx.root_session_id());
            let limit_ms = args.timeout.map(|s| s.saturating_mul(1_000));
            let win = |e| {
                limit_ms.map_or(POLL_WINDOW_MS, |l| {
                    l.saturating_sub(e).clamp(1, POLL_WINDOW_MS)
                })
            };
            let started = nanocode_platform::now();
            let cwd = Some(self.workspace.to_string_lossy().into_owned());
            let req = ExecCommand::new(
                args.command,
                cwd,
                None,
                Some(false),
                false,
                Some(win(0)),
                Some(usize::MAX),
            )
            .with_output_unit(OutputUnit::Chars)
            .from_caller(caller)
            .with_session(env);
            let mut res = self.shell.execute(req, &self.workspace).await;
            let mut out = std::mem::take(&mut res.output);
            while res.exit_code.is_none()
                && let Some(sid) = res.session_id
            {
                let elapsed = u64::try_from(nanocode_platform::elapsed(started).as_millis())
                    .unwrap_or(u64::MAX);
                if let (Some(limit), Some(secs)) = (limit_ms, args.timeout)
                    && elapsed >= limit
                {
                    self.shell.terminate(sid, Some(caller.to_owned())).await;
                    return Ok(ToolOutput::error(format!(
                        "{out}\n\nCommand timed out after {secs} seconds"
                    )));
                }
                let sid = match i32::try_from(sid) {
                    Ok(id) => id,
                    Err(e) => return Ok(ToolOutput::error(e.to_string())),
                };
                let poll =
                    WriteStdin::new(sid, String::new(), Some(win(elapsed)), Some(usize::MAX))
                        .with_output_unit(OutputUnit::Chars)
                        .from_caller(caller);
                res = self.shell.write_stdin(poll).await;
                out.push_str(&res.output);
            }
            Ok(match res.exit_code {
                Some(0) => ToolOutput::text(out),
                Some(c) => ToolOutput::error(format!("{out}\n\nCommand exited with code {c}")),
                None => ToolOutput::error(
                    res.error
                        .unwrap_or_else(|| "Command failed to execute".into()),
                ),
            })
        })
    }
}

pub fn host_tools(
    workspace: PathBuf,
    _files: Arc<dyn FileHost>,
    shell: Arc<dyn ShellExecutor>,
) -> Result<Tools, ToolsBuildError> {
    local_tools(workspace, shell)
}

pub fn local_tools(
    workspace: PathBuf,
    shell: Arc<dyn ShellExecutor>,
) -> Result<Tools, ToolsBuildError> {
    Tools::builder()
        .without_defaults()
        .tool(ShellTool { shell, workspace })
        .build()
}
