use std::{collections::HashMap, path::PathBuf, sync::Arc};

use nanocode_process_contracts::{
    ExecCommand, ExecCommandResult, JOB_TOOLS, MAX_POLL_YIELD_MS, MIN_POLL_YIELD_MS, ShellExecutor,
    WriteStdin, effective_token_limit,
};
use nanocode_sync::Atom;
use nanocode_tools::{RunningTask, ToolCallFuture, ToolDefinition};
use serde::Deserialize;
use serde_json::json;

use super::{
    Tool, ToolContext, ToolInput, ToolOutput, ToolResult,
    shell::{output_limit, running_tasks},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JobTool {
    Start,
    Wait,
    Kill,
}

impl JobTool {
    pub const ALL: [Self; 3] = [Self::Start, Self::Wait, Self::Kill];

    #[must_use]
    pub const fn name(self) -> &'static str {
        JOB_TOOLS[self as usize]
    }

    #[must_use]
    pub fn definition(self) -> ToolDefinition {
        match self {
            Self::Start => ToolDefinition::function(
                self.name(),
                "Starts a shell command as a background job and returns at once with its session_id. Use it for anything that can run longer than a few seconds: builds and compiles (make, cargo, R package installs), test suites, training or benchmark runs, downloads, video or OCR passes, servers. The job keeps running while you do other work; nothing stops it when your call returns. Check it with job_wait, which waits for the job to exit and returns only the last lines of its output, and stop it with job_kill. Prefer one job_wait with a long yield_time_ms over many short polls, and never restart a job that is still running.",
                nanocode_tools::json_schema!({
                    "type": "object",
                    "properties": {
                        "cmd": { "type": "string", "description": "Shell command to run." },
                        "workdir": { "type": "string", "description": "Working directory for the command. Defaults to the turn cwd." },
                        "tty": { "type": "boolean", "description": "True allocates a PTY so the job can read input later through write_stdin; false or omitted uses plain pipes." }
                    },
                    "required": ["cmd"],
                    "additionalProperties": false
                }),
            ),
            Self::Wait => ToolDefinition::function(
                self.name(),
                format!(
                    "Waits for a background job to exit, up to yield_time_ms, and returns its status with the last lines of its output (the middle of long output is dropped, so the end of a build log or test run is what you see). Returns as soon as the job exits. yield_time_ms defaults to {MAX_POLL_YIELD_MS} ms, its maximum, and is at least {MIN_POLL_YIELD_MS} ms; while the job runs, call it again rather than polling with short waits. A job that is still running reports the latest lines it printed, also when it printed nothing new."
                ),
                nanocode_tools::lazy_json_schema!(json!({
                    "type": "object",
                    "properties": {
                        "session_id": { "type": "number", "description": "The job's session_id from job_start or exec_command." },
                        "yield_time_ms": { "type": "number", "description": format!("How long to wait for the job to exit. Defaults to {MAX_POLL_YIELD_MS} ms; effective range is {MIN_POLL_YIELD_MS}-{MAX_POLL_YIELD_MS} ms.") },
                        "tail_lines": { "type": "number", "description": "Return at most this many trailing lines of output. Defaults to as many as the output budget holds." },
                        "max_output_tokens": { "type": "number", "description": "Output token budget. Defaults to 10000 tokens; larger requests may be capped by policy." }
                    },
                    "required": ["session_id"],
                    "additionalProperties": false
                })),
            ),
            Self::Kill => ToolDefinition::function(
                self.name(),
                format!(
                    "Stops a background job by interrupting its process group, waits up to {MIN_POLL_YIELD_MS} ms for it to exit, and returns its status with the last lines of its output."
                ),
                nanocode_tools::json_schema!({
                    "type": "object",
                    "properties": { "session_id": { "type": "number", "description": "The job's session_id." } },
                    "required": ["session_id"],
                    "additionalProperties": false
                }),
            ),
        }
    }

    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.name() == name)
    }
}

#[derive(Clone, Default)]
pub struct JobTails(Arc<Atom<HashMap<i64, String>>>);

impl JobTails {
    fn update(&self, session_id: i64, output: &str, limit: usize, remove: bool) -> String {
        self.0.update(|tails| {
            let tail = tails.entry(session_id).or_default();
            tail.push_str(output);
            if tail.len() > limit {
                let cut = tail.ceil_char_boundary(tail.len() - limit);
                tail.drain(..cut);
            }
            let out = tail.clone();
            if remove {
                tails.remove(&session_id);
            }
            out
        })
    }
}

pub struct JobHandler {
    kind: JobTool,
    workspace: PathBuf,
    sessions: Arc<dyn ShellExecutor>,
    tails: JobTails,
}

impl JobHandler {
    #[must_use]
    pub fn all(workspace: &std::path::Path, sessions: &Arc<dyn ShellExecutor>) -> Vec<Arc<Self>> {
        let tails = JobTails::default();
        JobTool::ALL
            .into_iter()
            .map(|kind| {
                Arc::new(Self {
                    kind,
                    workspace: workspace.to_path_buf(),
                    sessions: Arc::clone(sessions),
                    tails: tails.clone(),
                })
            })
            .collect()
    }

    #[must_use]
    pub const fn kind(&self) -> JobTool {
        self.kind
    }

    async fn run(&self, input: ToolInput, context: ToolContext<'_>) -> ToolResult {
        match self.kind {
            JobTool::Start => {
                let args: StartArgs = input.decode_json()?;
                let (max_tokens, unit) = output_limit(None, context);
                let cmd = ExecCommand::new(
                    args.cmd.clone(),
                    args.workdir,
                    None,
                    None,
                    args.tty,
                    Some(0),
                    Some(max_tokens),
                )
                .with_output_unit(unit)
                .with_output_token_budget(context.output_token_budget())
                .from_caller(context.session_id());
                let res = self.sessions.execute(cmd, &self.workspace).await;
                Ok(self.report(&res, max_tokens, None, Started::Now(&args.cmd)))
            }
            JobTool::Wait | JobTool::Kill => {
                let (session_id, chars, yield_ms, tail_lines, requested) =
                    if self.kind == JobTool::Wait {
                        let a: WaitArgs = input.decode_json()?;
                        (
                            a.session_id,
                            String::new(),
                            a.yield_time_ms.unwrap_or(MAX_POLL_YIELD_MS),
                            a.tail_lines,
                            a.max_output_tokens,
                        )
                    } else {
                        let a: KillArgs = input.decode_json()?;
                        (
                            a.session_id,
                            "\u{3}".to_owned(),
                            MIN_POLL_YIELD_MS,
                            None,
                            None,
                        )
                    };
                let (max_tokens, unit) = output_limit(requested, context);
                let req = WriteStdin::new(session_id, chars, Some(yield_ms), Some(max_tokens))
                    .with_output_unit(unit)
                    .from_caller(context.session_id());
                let res = self.sessions.write_stdin(req).await;
                Ok(self.report(
                    &res,
                    max_tokens,
                    tail_lines,
                    Started::Before(i64::from(session_id)),
                ))
            }
        }
    }

    fn report(
        &self,
        res: &ExecCommandResult,
        max_tokens: usize,
        tail_lines: Option<usize>,
        started: Started<'_>,
    ) -> ToolOutput {
        if let Some(err) = &res.error {
            return ToolOutput::error(err.replacen(
                "write_stdin failed",
                &format!("{} failed", self.kind.name()),
                1,
            ));
        }
        let limit = effective_token_limit(Some(max_tokens));
        let tail = match (res.session_id, started) {
            (Some(id), _) => self.tails.update(id, &res.output, limit, false),
            (None, Started::Before(id)) => self.tails.update(id, &res.output, limit, true),
            (None, Started::Now(_)) => res.output.clone(),
        };
        let tail = match tail_lines {
            Some(0) => String::new(),
            Some(n) => {
                let t = tail.trim_end_matches('\n');
                let start = t.rmatch_indices('\n').nth(n - 1).map_or(0, |(i, _)| i + 1);
                t[start..].to_owned()
            }
            None => tail,
        };
        let mut status = match (res.session_id, res.exit_code, started) {
            (Some(id), _, Started::Now(cmd)) => format!(
                "Job {id} started: `{cmd}`. It runs in the background; call job_wait({{ session_id: {id} }}) to wait for it."
            ),
            (Some(id), _, Started::Before(_)) => format!(
                "Job {id} is still running after {:.1} s of waiting.",
                res.wall_time_seconds
            ),
            (None, Some(code), _) => format!(
                "Job exited with code {code} after {:.1} s of waiting.",
                res.wall_time_seconds
            ),
            (None, None, _) => "Job ended without an exit code.".to_owned(),
        };
        if let Some(left) = res.time_left_seconds {
            status = format!("{status}\nTime left: {left} seconds");
        }
        let text = if tail.is_empty() {
            format!("{status}\nNo output yet.")
        } else {
            format!("{status}\nLast output:\n{tail}")
        };
        let mut structured = json!({ "wall_time_seconds": res.wall_time_seconds, "output": tail });
        if let Some(id) = res.session_id {
            structured["session_id"] = json!(id);
        }
        if let Some(code) = res.exit_code {
            structured["exit_code"] = json!(code);
        }
        ToolOutput::text(text)
            .with_structured_result(structured)
            .with_process_trace(
                res.exit_code,
                res.session_id,
                res.original_token_count,
                res.output.len(),
                res.wall_time_seconds,
            )
    }
}

#[derive(Clone, Copy)]
enum Started<'a> {
    Now(&'a str),
    Before(i64),
}

impl Tool for JobHandler {
    fn definition(&self) -> ToolDefinition {
        self.kind.definition()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn running_tasks(&self) -> Vec<RunningTask> {
        if self.kind == JobTool::Start {
            running_tasks(self.sessions.as_ref())
        } else {
            Vec::new()
        }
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
        Box::pin(self.run(input, context))
    }
}

#[derive(Deserialize)]
struct StartArgs {
    cmd: String,
    #[serde(default)]
    workdir: Option<String>,
    #[serde(default)]
    tty: bool,
}

#[derive(Deserialize)]
struct WaitArgs {
    session_id: i32,
    #[serde(default)]
    yield_time_ms: Option<u64>,
    #[serde(default)]
    tail_lines: Option<usize>,
    #[serde(default)]
    max_output_tokens: Option<usize>,
}

#[derive(Deserialize)]
struct KillArgs {
    session_id: i32,
}
