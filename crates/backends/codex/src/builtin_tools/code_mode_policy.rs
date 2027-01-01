use std::{
    collections::BTreeSet,
    sync::{Arc, LazyLock},
    time::Duration,
};

use nanocode_process_contracts::{
    DEFAULT_EXEC_YIELD_MS, DEFAULT_POLL_YIELD_MS, DEFAULT_WRITE_YIELD_MS, JOB_TOOLS,
    MAX_EXEC_YIELD_MS, MAX_POLL_YIELD_MS, MIN_POLL_YIELD_MS,
};
use nanocode_tool_host::{
    CodeModeToolObservation, CodeModeToolPolicy, FileAccess, WorkspaceToolRouting,
    contract::ToolOutputContent,
};
use nanocode_tools::ToolDefinition;
use serde_json::Value;

use super::{StandardTool, jobs::JobTool};

static POLICY: LazyLock<Arc<dyn CodeModeToolPolicy>> =
    LazyLock::new(|| Arc::new(StandardToolPolicy));
static JOBS_HIDDEN: LazyLock<Arc<dyn CodeModeToolPolicy>> = LazyLock::new(|| Arc::new(JobsHidden));

pub(crate) fn standard_tool_policy() -> Arc<dyn CodeModeToolPolicy> {
    Arc::clone(&POLICY)
}

pub(crate) fn jobs_hidden_policy() -> Arc<dyn CodeModeToolPolicy> {
    Arc::clone(&JOBS_HIDDEN)
}

struct JobsHidden;

impl CodeModeToolPolicy for JobsHidden {
    fn hidden_host_tool(&self, name: &str) -> bool {
        JOB_TOOLS.contains(&name)
    }
}

struct StandardToolPolicy;

impl CodeModeToolPolicy for StandardToolPolicy {
    fn workspace_routing(&self, name: &str) -> Option<WorkspaceToolRouting> {
        match name {
            n if n == StandardTool::ExecCommand.name() => Some(WorkspaceToolRouting::ProcessStart),
            n if n == StandardTool::WriteStdin.name() => Some(WorkspaceToolRouting::ProcessInput),
            n if n == StandardTool::ViewImage.name() => Some(WorkspaceToolRouting::Path),
            n if n == StandardTool::ApplyPatch.name() => Some(WorkspaceToolRouting::Patch),
            _ => JobTool::named(name).map(|t| match t {
                JobTool::Start => WorkspaceToolRouting::ProcessStart,
                JobTool::Wait | JobTool::Kill => WorkspaceToolRouting::ProcessInput,
            }),
        }
    }

    fn file_access(&self, name: &str, input: &Value) -> Vec<FileAccess> {
        if StandardTool::ApplyPatch.name() != name {
            return Vec::new();
        }
        super::apply_patch::touched_paths(input)
            .into_iter()
            .map(FileAccess::Write)
            .collect()
    }

    fn returns_within(&self, name: &str, input: &Value) -> Option<Duration> {
        let req = input.get("yield_time_ms").and_then(|v| {
            v.as_u64().or_else(|| {
                v.as_f64()
                    .filter(|n| n.is_finite() && *n >= 0.0)
                    .map(|n| n.round().min(u64::MAX as f64) as u64)
            })
        });
        let (def, min, max) = if name == StandardTool::ExecCommand.name() {
            (
                DEFAULT_EXEC_YIELD_MS,
                DEFAULT_WRITE_YIELD_MS,
                MAX_EXEC_YIELD_MS,
            )
        } else if name == StandardTool::WriteStdin.name() {
            if input
                .get("chars")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                (
                    DEFAULT_POLL_YIELD_MS,
                    DEFAULT_WRITE_YIELD_MS,
                    MAX_POLL_YIELD_MS,
                )
            } else {
                (
                    DEFAULT_WRITE_YIELD_MS,
                    DEFAULT_WRITE_YIELD_MS,
                    MAX_EXEC_YIELD_MS,
                )
            }
        } else if matches!(JobTool::named(name), Some(JobTool::Wait)) {
            (MAX_POLL_YIELD_MS, MIN_POLL_YIELD_MS, MAX_POLL_YIELD_MS)
        } else {
            return None;
        };
        Some(Duration::from_millis(
            req.unwrap_or(def).clamp(min, max).saturating_add(2_000),
        ))
    }

    fn direct_host_tool(&self, name: &str) -> bool {
        [
            StandardTool::ExecCommand,
            StandardTool::WriteStdin,
            StandardTool::UpdatePlan,
            StandardTool::ApplyPatch,
            StandardTool::ViewImage,
        ]
        .into_iter()
        .any(|t| t.name() == name)
            || JobTool::named(name).is_some()
    }

    fn hidden_host_tool(&self, name: &str) -> bool {
        ["Bash", "Read", "Edit", "Write", "TaskOutput", "TaskStop"].contains(&name)
    }

    fn code_mode_definition(&self, definition: &ToolDefinition) -> Option<ToolDefinition> {
        [StandardTool::ExecCommand, StandardTool::WriteStdin]
            .into_iter()
            .find_map(|t| t.code_mode_definition(definition))
    }

    fn append_observation_content(
        &self,
        calls: &[CodeModeToolObservation<'_>],
        content: &mut Vec<ToolOutputContent>,
    ) {
        if !crate::sim::mutated(crate::sim::Mutation::NestedPdfHidden) {
            nanocode_tool_host::append_nested_files(calls, StandardTool::ViewImage.name(), content);
        }
        let (exec_cmd, write_stdin) = (
            StandardTool::ExecCommand.name(),
            StandardTool::WriteStdin.name(),
        );
        let mut running = BTreeSet::new();
        for obs in calls {
            let call = obs.call;
            let job = JobTool::named(&call.name);
            if call.name != exec_cmd && call.name != write_stdin && job.is_none() {
                continue;
            }
            if (call.name == write_stdin || matches!(job, Some(JobTool::Wait | JobTool::Kill)))
                && let Some(id) = call.input.get("session_id").and_then(Value::as_i64)
            {
                running.remove(&id);
            }
            if let Some(id) = obs.process_trace.and_then(|t| t.session_id).or_else(|| {
                call.structured_result
                    .get("session_id")
                    .and_then(Value::as_i64)
            }) {
                running.insert(id);
            }
        }
        for id in running {
            let mentioned = content.iter().any(|item| {
                matches!(item, ToolOutputContent::InputText { text } if serde_json::from_str::<Value>(text).is_ok_and(|v| {
                    v.as_i64() == Some(id) || v.get("session_id").and_then(Value::as_i64) == Some(id)
                }))
            });
            if !mentioned {
                content.push(ToolOutputContent::InputText {
                    text: format!(
                        "Nested shell process is still running with session ID {id}. Resume it with tools.{write_stdin}({{ session_id: {id}, chars: \"\" }})."
                    ),
                });
            }
        }
    }
}
