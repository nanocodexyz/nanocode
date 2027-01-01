use std::{path::PathBuf, sync::Arc};

use nanocode_process_contracts::{
    DEFAULT_MAX_OUTPUT_TOKENS, ExecCommand, ExecCommandResult, OutputUnit, ShellExecutor,
    WriteStdin, effective_token_limit, redact_and_limit_in,
};
use nanocode_tools::{RunningTask, ToolCallFuture, ToolDefinition};
use nanocode_types::Model;
use serde::Deserialize;

use super::{
    StandardTool, Tool, ToolContext, ToolInput, ToolOutput, ToolResult,
    apply_patch::{Patches, heredoc},
};

pub(crate) fn running_tasks(sessions: &dyn ShellExecutor) -> Vec<RunningTask> {
    sessions
        .running()
        .into_iter()
        .map(|p| RunningTask {
            id: p.session_id.to_string(),
            label: p.command,
            silent_for: p.silent_for,
        })
        .collect()
}

pub(crate) struct ExecCommandHandler {
    patches: Patches,
    sessions: Arc<dyn ShellExecutor>,
    workspace: PathBuf,
}

impl ExecCommandHandler {
    pub(crate) const fn new(
        workspace: PathBuf,
        sessions: Arc<dyn ShellExecutor>,
        patches: Patches,
    ) -> Self {
        Self {
            patches,
            sessions,
            workspace,
        }
    }
}

impl Tool for ExecCommandHandler {
    fn definition(&self) -> ToolDefinition {
        StandardTool::ExecCommand.definition()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn running_tasks(&self) -> Vec<RunningTask> {
        running_tasks(self.sessions.as_ref())
    }

    fn execute<'a, 'b, 'c>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> ToolCallFuture<'c, ToolResult>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        Box::pin(async move {
            let mut args: ExecCommandArguments = input.decode_json()?;
            let mut summary = String::new();
            loop {
                let Some((patch, cd, rest)) = (match heredoc(&args.cmd) {
                    Ok(p) => p,
                    Err(e) => return Ok(ToolOutput::error(e)),
                }) else {
                    break;
                };
                let dir = self
                    .workspace
                    .join(args.workdir.as_deref().unwrap_or_default())
                    .join(cd.as_deref().unwrap_or_default());
                let applied = match self.patches.apply(patch, dir.clone(), context).await {
                    Ok(a) => a,
                    Err(e) => return Ok(ToolOutput::error(e)),
                };
                if !summary.is_empty() && !summary.ends_with('\n') {
                    summary.push('\n');
                }
                summary.push_str(&applied);
                if cd.is_some() {
                    args.workdir = Some(dir.to_string_lossy().into_owned());
                }
                args.cmd = rest;
                if args.cmd.is_empty() {
                    let (limit, unit) = shell_output_limit(args.max_output_tokens, context);
                    let res = ExecCommandResult {
                        chunk_id: None,
                        error: None,
                        exit_code: Some(0),
                        original_token_count: None,
                        output: summary,
                        session_id: None,
                        time_left_seconds: None,
                        wall_time_seconds: 0.0,
                    };
                    return Ok(shell_execution(&res, limit, unit));
                }
            }
            let (limit, unit) = shell_output_limit(args.max_output_tokens, context);
            let cmd = ExecCommand::new(
                args.cmd,
                args.workdir,
                args.shell,
                args.login,
                args.tty,
                args.yield_time_ms,
                limit,
            )
            .with_output_unit(unit)
            .with_min_wait_ms(context.tool_settings().min_wait_ms)
            .from_caller(context.session_id());
            let mut res = self.sessions.execute(cmd, &self.workspace).await;
            if !summary.is_empty() && !summary.ends_with('\n') && !res.output.is_empty() {
                summary.push('\n');
            }
            res.output.insert_str(0, &summary);
            Ok(shell_execution(&res, limit, unit))
        })
    }
}

pub(crate) struct WriteStdinHandler {
    sessions: Arc<dyn ShellExecutor>,
}

impl WriteStdinHandler {
    pub(crate) const fn new(sessions: Arc<dyn ShellExecutor>) -> Self {
        Self { sessions }
    }
}

impl Tool for WriteStdinHandler {
    fn definition(&self) -> ToolDefinition {
        StandardTool::WriteStdin.definition()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn execute<'a, 'b, 'c>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> ToolCallFuture<'c, ToolResult>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        Box::pin(async move {
            let args: WriteStdinArguments = input.decode_json()?;
            let (limit, unit) = shell_output_limit(args.max_output_tokens, context);
            let req = WriteStdin::new(args.session_id, args.chars, args.yield_time_ms, limit)
                .with_output_unit(unit)
                .with_min_wait_ms(context.tool_settings().min_wait_ms)
                .from_caller(context.session_id());
            Ok(shell_execution(
                &self.sessions.write_stdin(req).await,
                limit,
                unit,
            ))
        })
    }
}

fn shell_output_limit(
    requested: Option<usize>,
    context: ToolContext<'_>,
) -> (Option<usize>, OutputUnit) {
    if context.deferred_output() {
        (requested, OutputUnit::Tokens)
    } else {
        let (limit, unit) = output_limit(requested, context);
        (Some(limit), unit)
    }
}

pub(crate) fn output_limit(
    requested: Option<usize>,
    context: ToolContext<'_>,
) -> (usize, OutputUnit) {
    let requested = requested.unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
    let budget = context.output_token_budget();
    let bytes = context
        .model()
        .parse::<Model>()
        .is_ok_and(Model::truncates_tool_output_by_bytes);
    if bytes && requested >= budget {
        (budget, OutputUnit::Chars)
    } else {
        (requested.min(budget), OutputUnit::Tokens)
    }
}

fn shell_execution(
    res: &ExecCommandResult,
    direct_limit: Option<usize>,
    unit: OutputUnit,
) -> ToolOutput {
    if let Some(error) = &res.error {
        return ToolOutput::error(error);
    }
    let structured = match serde_json::to_value(res) {
        Ok(v) => v,
        Err(e) => return ToolOutput::error(format!("failed to encode tool result: {e}")),
    };
    let mut lines = Vec::new();
    if let Some(id) = res.chunk_id.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!("Chunk ID: {id}"));
    }
    lines.push(format!("Wall time: {:.4} seconds", res.wall_time_seconds));
    if let Some(left) = res.time_left_seconds {
        lines.push(format!("Time left: {left} seconds"));
    }
    if let Some(code) = res.exit_code {
        lines.push(format!("Process exited with code {code}"));
    }
    if let Some(id) = res.session_id {
        lines.push(format!("Process running with session ID {id}"));
    }
    if let Some(tokens) = res.original_token_count {
        lines.push(format!("Original token count: {tokens}"));
    }
    lines.push("Output:".to_owned());
    lines.push(if res.original_token_count.is_some() {
        res.output.clone()
    } else {
        redact_and_limit_in(
            res.output.clone(),
            &[],
            effective_token_limit(direct_limit),
            unit,
        )
        .0
    });
    ToolOutput::text(lines.join("\n"))
        .with_structured_result(structured)
        .with_process_trace(
            res.exit_code,
            res.session_id,
            res.original_token_count,
            res.output.len(),
            res.wall_time_seconds,
        )
}

#[derive(Deserialize)]
struct ExecCommandArguments {
    cmd: String,
    #[serde(default, rename = "justification")]
    _justification: Option<String>,
    #[serde(default)]
    workdir: Option<String>,
    #[serde(default)]
    shell: Option<String>,
    #[serde(default)]
    login: Option<bool>,
    #[serde(default)]
    tty: bool,
    #[serde(default)]
    yield_time_ms: Option<u64>,
    #[serde(default)]
    max_output_tokens: Option<usize>,
    #[serde(default, rename = "prefix_rule")]
    _prefix_rule: Option<Vec<String>>,
    #[serde(default, rename = "sandbox_permissions")]
    _sandbox_permissions: Option<String>,
}

#[derive(Deserialize)]
struct WriteStdinArguments {
    session_id: i32,
    #[serde(default)]
    chars: String,
    #[serde(default)]
    yield_time_ms: Option<u64>,
    #[serde(default)]
    max_output_tokens: Option<usize>,
}
