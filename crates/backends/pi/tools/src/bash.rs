use crate::truncate::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, TruncatedBy, format_size, truncate_tail,
};
use nanocode_process_contracts::{
    ExecCommand, FileHost, OutputUnit, SessionEnvironment, ShellExecutor, WriteStdin,
};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const POLL_MS: u64 = 10_000;
const UNLIMITED: usize = 64 * 1024 * 1024;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

fn temp_output_path() -> PathBuf {
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = nanocode_platform::system_time()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let hash = (nanos as u64) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    PathBuf::from(format!("/tmp/pi-bash-{hash:016x}.log"))
}

pub async fn run(
    shell: &dyn ShellExecutor,
    files: &dyn FileHost,
    cwd: &Path,
    environment: Option<&SessionEnvironment>,
    caller: &str,
    args: &Value,
) -> Result<String, String> {
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing required parameter: command".to_owned())?;
    let timeout_secs = args
        .get("timeout")
        .and_then(Value::as_f64)
        .filter(|s| s.is_finite() && *s > 0.0);
    let timeout_ms = timeout_secs.map(|s| (s * 1000.0).ceil() as u64);
    let initial_wait = timeout_ms.map_or(POLL_MS, |l| l.clamp(1, POLL_MS));
    let started = nanocode_platform::now();
    let mut req = ExecCommand::new(
        command.to_owned(),
        Some(cwd.to_string_lossy().into_owned()),
        None,
        Some(false),
        false,
        Some(initial_wait),
        Some(UNLIMITED),
    )
    .with_output_unit(OutputUnit::Chars)
    .from_caller(caller.to_owned());
    if let Some(env) = environment {
        req = req.with_session(env.clone());
    }

    let mut result = shell.execute(req, cwd).await;
    let mut full = result.output.clone();
    let mut timed_out = false;
    while result.exit_code.is_none() {
        let Some(sid) = result.session_id else { break };
        let elapsed =
            u64::try_from(nanocode_platform::elapsed(started).as_millis()).unwrap_or(u64::MAX);
        if let Some(limit) = timeout_ms
            && elapsed >= limit
        {
            shell.terminate(sid, Some(caller.to_owned())).await;
            timed_out = true;
            break;
        }
        let wait = timeout_ms.map_or(POLL_MS, |l| l.saturating_sub(elapsed).clamp(1, POLL_MS));
        let stdin = WriteStdin::new(
            i32::try_from(sid).unwrap_or_default(),
            String::new(),
            Some(wait),
            Some(UNLIMITED),
        )
        .with_output_unit(OutputUnit::Chars)
        .from_caller(caller.to_owned());
        result = shell.write_stdin(stdin).await;
        full.push_str(&result.output);
    }

    let tr = truncate_tail(&full, DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES);
    let mut out = if tr.content.is_empty() {
        "(no output)".to_owned()
    } else {
        tr.content
    };
    if tr.truncated {
        let path = temp_output_path();
        let note = match files.write(&path, &full).await {
            Ok(()) => format!("Full output: {}", path.display()),
            Err(_) => "Full output could not be saved to disk".to_owned(),
        };
        let (start, end) = (tr.total_lines - tr.output_lines + 1, tr.total_lines);
        let footer = if tr.last_line_partial {
            let line_sz = format_size(full.split('\n').next_back().map_or(0, str::len));
            format!(
                "Showing last {} of line {start} (line is {line_sz}). {note}",
                format_size(tr.output_bytes)
            )
        } else if tr.truncated_by == Some(TruncatedBy::Lines) {
            format!("Showing lines {start}-{end} of {end}. {note}")
        } else {
            format!(
                "Showing lines {start}-{end} of {end} ({} limit). {note}",
                format_size(DEFAULT_MAX_BYTES)
            )
        };
        out.push_str(&format!("\n\n[{footer}]"));
    }

    let err_with = |s: String| {
        if full.is_empty() {
            s
        } else {
            format!("{out}\n\n{s}")
        }
    };
    if timed_out {
        let secs = timeout_secs.unwrap_or(0.0);
        let disp = if secs.fract().abs() < f64::EPSILON {
            format!("{}", secs as u64)
        } else {
            format!("{secs}")
        };
        return Err(err_with(format!("Command timed out after {disp} seconds")));
    }
    match result.exit_code {
        Some(0) => Ok(out),
        Some(code) => Err(err_with(format!("Command exited with code {code}"))),
        None => Err(result
            .error
            .unwrap_or_else(|| "Command failed to execute".to_owned())),
    }
}
