use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

const EDIT_POLL: Duration = Duration::from_millis(50);
const PROBE_TICKS: u8 = 5;
const TIMEOUT: Duration = Duration::from_secs(5);
const SPLIT_LUA: &str = concat!(
    "(function() ",
    "local args = vim.json.decode(_A); ",
    "vim.cmd('botright vnew'); ",
    "local ok, job = pcall(vim.fn.termopen, args); ",
    "if not ok or job <= 0 then ",
    "vim.cmd('close'); ",
    "error(ok and 'could not start nanocode' or job) ",
    "end; ",
    "vim.cmd('wincmd p'); ",
    "return job end)()",
);
const EDIT_LUA: &str = "vim.schedule(function() local args = vim.json.decode(_A); vim.cmd('botright split ' .. vim.fn.fnameescape(args[1])); local buf = vim.api.nvim_get_current_buf(); vim.bo[buf].bufhidden = 'wipe'; vim.bo[buf].filetype = 'markdown'; vim.api.nvim_create_autocmd('BufWipeout', { buffer = buf, once = true, callback = function() vim.fn.writefile({'done'}, args[2]) end }) end)";

pub(crate) enum HostEditOutcome {
    Closed(String),
    Disconnected(String),
    Failed(String),
}

pub(crate) fn server() -> Option<OsString> {
    env::var_os("NVIM").filter(|value| !value.is_empty())
}

pub(crate) fn split_arguments(
    address: &OsString,
    arguments: &[OsString],
) -> Result<Vec<OsString>, String> {
    let words = arguments
        .iter()
        .map(|arg| {
            arg.to_str()
                .ok_or_else(|| format!("{} is not valid UTF-8", arg.to_string_lossy()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let encoded = serde_json::to_string(&words)
        .map_err(|e| format!("could not encode split arguments: {e}"))?;
    Ok(remote_expr_arguments(
        address,
        &luaeval(SPLIT_LUA, &encoded),
    ))
}

pub(crate) async fn edit_in_host(address: OsString, path: PathBuf) -> HostEditOutcome {
    let Some(path_str) = path.to_str() else {
        return HostEditOutcome::Failed(format!("{} is not valid UTF-8", path.display()));
    };
    let mut sentinel_name = path.as_os_str().to_os_string();
    sentinel_name.push(".done");
    let sentinel = PathBuf::from(sentinel_name);
    let Some(sentinel_str) = sentinel.to_str() else {
        return HostEditOutcome::Failed(format!("{} is not valid UTF-8", sentinel.display()));
    };
    drop(nanocode_executor::fs::remove_file(&sentinel).await);
    let encoded = match serde_json::to_string(&[path_str, sentinel_str]) {
        Ok(encoded) => encoded,
        Err(error) => {
            return HostEditOutcome::Failed(format!("could not encode editor paths: {error}"));
        }
    };
    if let Err(error) = run_remote_expr(&address, &luaeval(EDIT_LUA, &encoded)).await {
        return HostEditOutcome::Failed(error);
    }
    let mut ticks = 0u8;
    loop {
        if nanocode_executor::fs::try_exists(&sentinel)
            .await
            .unwrap_or(false)
        {
            return finish_edit(&path, &sentinel).await;
        }
        ticks = ticks.saturating_add(1);
        if ticks >= PROBE_TICKS {
            ticks = 0;
            if let Err(error) = run_remote_expr(&address, "1").await {
                return if nanocode_executor::fs::try_exists(&sentinel)
                    .await
                    .unwrap_or(false)
                {
                    finish_edit(&path, &sentinel).await
                } else {
                    HostEditOutcome::Disconnected(error)
                };
            }
        }
        nanocode_platform::sleep(EDIT_POLL).await;
    }
}

pub(crate) fn checktime() {
    let Some(address) = server() else {
        return;
    };
    nanocode_platform::spawn_task(async move {
        drop(
            nanocode_executor::process::Command::new("nvim")
                .args(remote_expr_arguments(
                    &address,
                    "execute('silent! checktime')",
                ))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .status()
                .await,
        );
    });
}

async fn finish_edit(path: &Path, sentinel: &Path) -> HostEditOutcome {
    drop(nanocode_executor::fs::remove_file(sentinel).await);
    match nanocode_executor::fs::read_to_string(path).await {
        Ok(text) => HostEditOutcome::Closed(text),
        Err(error) => {
            HostEditOutcome::Disconnected(format!("could not read {}: {error}", path.display()))
        }
    }
}

async fn run_remote_expr(address: &OsString, expr: &str) -> Result<(), String> {
    let mut command = nanocode_executor::process::Command::new("nvim");
    command
        .args(remote_expr_arguments(address, expr))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = nanocode_platform::timeout(TIMEOUT, command.output())
        .await
        .map_err(|_| "nvim --server timed out".to_owned())?
        .map_err(|error| format!("could not run nvim --server: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("nvim exited with {}", output.status)
        } else {
            format!("nvim failed: {stderr}")
        });
    }
    Ok(())
}

fn remote_expr_arguments(address: &OsString, expr: &str) -> Vec<OsString> {
    vec![
        "--server".into(),
        address.clone(),
        "--remote-expr".into(),
        expr.into(),
    ]
}

fn luaeval(code: &str, payload: &str) -> String {
    format!(
        "luaeval('{}', '{}')",
        code.replace('\'', "''"),
        payload.replace('\'', "''")
    )
}
