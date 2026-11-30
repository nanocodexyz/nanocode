use std::{
    fmt, io,
    process::{ExitStatus, Stdio},
    string::FromUtf8Error,
};

use nanocode_executor::process::Command;
use serde::{Deserialize, de::DeserializeOwned};

const TERMINAL: &str = "com.superlogical.terminal";

#[derive(Debug)]
pub(crate) enum Error {
    Io(io::Error),
    Command { args: String, status: ExitStatus },
    Utf8(FromUtf8Error),
    Json(serde_json::Error),
}

impl Error {
    pub(crate) fn is_missing_cli(&self) -> bool {
        matches!(self, Self::Io(error) if error.kind() == io::ErrorKind::NotFound)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "could not run rex: {error}"),
            Self::Command { args, status } => write!(f, "rex {args} failed with {status}"),
            Self::Utf8(error) => write!(f, "rex returned invalid UTF-8: {error}"),
            Self::Json(error) => write!(
                f,
                "rex returned invalid JSON at line {}, column {}",
                error.line(),
                error.column()
            ),
        }
    }
}

pub(crate) fn current_block() -> Option<String> {
    std::env::var("REX_BLOCK").ok().filter(|id| !id.is_empty())
}

pub(crate) async fn run(args: &[&str]) -> Result<String, Error> {
    let output = Command::new("rex")
        .arg("--autostart=false")
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(Error::Io)?;
    if !output.status.success() {
        return Err(Error::Command {
            args: args
                .iter()
                .copied()
                .take_while(|arg| !arg.starts_with('-'))
                .collect::<Vec<_>>()
                .join(" "),
            status: output.status,
        });
    }
    String::from_utf8(output.stdout).map_err(Error::Utf8)
}

pub(crate) async fn json<T: DeserializeOwned>(args: &[&str]) -> Result<T, Error> {
    serde_json::from_str(&run(args).await?).map_err(Error::Json)
}

#[derive(Deserialize)]
pub(crate) struct Block {
    block_id: String,
    creator_name: String,
    label: String,
    window_id: Option<String>,
}

impl Block {
    pub(crate) fn id(&self) -> &str {
        &self.block_id
    }

    pub(crate) fn is_terminal(&self) -> bool {
        self.creator_name == TERMINAL
    }

    pub(crate) fn label(&self) -> &str {
        &self.label
    }

    pub(crate) fn window_id(&self) -> Option<&str> {
        self.window_id.as_deref()
    }
}

#[derive(Deserialize)]
struct Blocks {
    blocks: Vec<Block>,
}

pub(crate) async fn blocks(current: &str) -> Result<Vec<Block>, Error> {
    let result: Blocks = json(&["block", "ls", "--session", current, "--json"]).await?;
    Ok(result.blocks)
}
