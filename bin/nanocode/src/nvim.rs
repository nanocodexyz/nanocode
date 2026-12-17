use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::Duration,
};

const EDIT_POLL_MS: u64 = 50;
const SPLIT_LUA: &str = "vim.schedule(function() vim.cmd('botright vsplit'); vim.fn.termopen(vim.json.decode(_A)); vim.cmd('wincmd p') end)";
const EDIT_LUA: &str = "vim.schedule(function() local args = vim.json.decode(_A); vim.cmd('botright split ' .. vim.fn.fnameescape(args[1])); local buf = vim.api.nvim_get_current_buf(); vim.bo[buf].bufhidden = 'wipe'; vim.bo[buf].filetype = 'markdown'; vim.api.nvim_create_autocmd('BufWipeout', { buffer = buf, once = true, callback = function() vim.fn.writefile({'done'}, args[2]) end }) end)";

pub(crate) fn server() -> Option<OsString> {
    env::var_os("NVIM").filter(|value| !value.is_empty())
}

pub(crate) fn split_arguments(
    address: &OsString,
    arguments: &[OsString],
) -> Result<Vec<OsString>, String> {
    let words = arguments
        .iter()
        .map(|argument| {
            argument
                .to_str()
                .ok_or_else(|| format!("{} is not valid UTF-8", argument.to_string_lossy()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let encoded = serde_json::to_string(&words)
        .map_err(|error| format!("could not encode split arguments: {error}"))?;
    Ok(remote_expr_arguments(
        address,
        &luaeval_expr(SPLIT_LUA, &encoded),
    ))
}

pub(crate) fn edit_in_host(path: &Path) -> Result<bool, String> {
    let Some(address) = server() else {
        return Ok(false);
    };
    let path_str = path
        .to_str()
        .ok_or_else(|| format!("{} is not valid UTF-8", path.display()))?;
    let sentinel = sentinel_path(path);
    let sentinel_str = sentinel
        .to_str()
        .ok_or_else(|| format!("{} is not valid UTF-8", sentinel.display()))?;
    drop(std::fs::remove_file(&sentinel));
    let encoded = serde_json::to_string(&[path_str, sentinel_str])
        .map_err(|error| format!("could not encode editor paths: {error}"))?;
    let args = remote_expr_arguments(&address, &luaeval_expr(EDIT_LUA, &encoded));
    let output = Command::new("nvim")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("could not run nvim --server: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("nvim exited with {}", output.status)
        } else {
            format!("nvim failed: {stderr}")
        });
    }
    let poll_interval = Duration::from_millis(EDIT_POLL_MS);
    while !sentinel.exists() {
        thread::sleep(poll_interval);
    }
    drop(std::fs::remove_file(&sentinel));
    Ok(true)
}

pub(crate) fn checktime() {
    let Some(address) = server() else {
        return;
    };
    nanocode_platform::spawn_task(async move {
        let mut command = nanocode_executor::process::Command::new("nvim");
        command
            .arg("--server")
            .arg(address)
            .arg("--remote-expr")
            .arg("execute('silent! checktime')")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        drop(command.status().await);
    });
}

fn sentinel_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".done");
    PathBuf::from(name)
}

fn remote_expr_arguments(address: &OsString, expr: &str) -> Vec<OsString> {
    vec![
        OsString::from("--server"),
        address.clone(),
        OsString::from("--remote-expr"),
        OsString::from(expr),
    ]
}

fn luaeval_expr(code: &str, payload: &str) -> String {
    let code = escape_vim_single(code);
    let payload = escape_vim_single(payload);
    format!("luaeval('{code}', '{payload}')")
}

fn escape_vim_single(text: &str) -> String {
    text.replace('\'', "''")
}
