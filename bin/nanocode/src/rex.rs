use std::{
    fmt, io,
    process::{ExitStatus, Stdio},
    string::FromUtf8Error,
};

use nanocode_executor::process::Command;
use serde::{Deserialize, de::DeserializeOwned};

const TERMINAL: &str = "com.superlogical.terminal";

pub(crate) enum Error {
    Io(io::Error),
    Command { args: String, status: ExitStatus },
    Utf8(FromUtf8Error),
    Json(serde_json::Error),
    MissingWindow(String),
}

impl Error {
    pub(crate) fn is_missing_cli(&self) -> bool {
        matches!(self, Self::Io(error) if error.kind() == io::ErrorKind::NotFound)
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for Error {}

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
            Self::MissingWindow(block) => write!(f, "rex did not report a tab for block {block}"),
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
                .take_while(|a| !a.starts_with('-'))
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
    pub(crate) block_id: String,
    creator_name: String,
    pub(crate) label: String,
    pub(crate) window_id: Option<String>,
}

impl Block {
    pub(crate) fn is_terminal(&self) -> bool {
        self.creator_name == TERMINAL
    }
}

#[derive(Deserialize)]
pub(crate) struct Window {
    pub(crate) window_id: String,
    pub(crate) label: String,
}

pub(crate) async fn blocks(current: &str) -> Result<Vec<Block>, Error> {
    #[derive(Deserialize)]
    struct List {
        blocks: Vec<Block>,
    }
    Ok(
        json::<List>(&["block", "ls", "--session", current, "--json"])
            .await?
            .blocks,
    )
}

pub(crate) async fn windows(session: &str) -> Result<Vec<Window>, Error> {
    #[derive(Deserialize)]
    struct List {
        windows: Vec<Window>,
    }
    Ok(
        json::<List>(&["window", "ls", "--session", session, "--json"])
            .await?
            .windows,
    )
}

#[derive(Default)]
pub(crate) struct LiveSessions(Vec<LiveBlock>);

struct LiveBlock {
    block: String,
    window: String,
    rex_session: String,
    session_ids: Vec<String>,
}

impl LiveSessions {
    pub(crate) fn windows<'a>(&'a self, session_id: &'a str) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .filter(move |live| live.session_ids.iter().any(|id| id == session_id))
            .map(|live| live.window.as_str())
    }
}

#[derive(Deserialize)]
struct Records<T> {
    records: Vec<T>,
}

#[derive(PartialEq, Eq, Deserialize)]
struct Owner {
    pid: u32,
    name: String,
}

pub(crate) async fn live_sessions() -> Result<LiveSessions, Error> {
    if current_block().is_none() {
        return Ok(LiveSessions::default());
    }
    #[derive(Deserialize)]
    struct Sessions {
        sessions: Vec<Session>,
    }
    #[derive(Deserialize)]
    struct Session {
        session_id: String,
    }
    let sessions: Sessions = match json(&["session", "ls", "--json"]).await {
        Ok(sessions) => sessions,
        Err(error) if error.is_missing_cli() => return Ok(LiveSessions::default()),
        Err(error) => return Err(error),
    };
    Ok(LiveSessions(
        nanocode_sync::try_join_in_order(
            sessions.sessions.iter().map(|s| live_blocks(&s.session_id)),
        )
        .await?
        .into_iter()
        .flatten()
        .collect(),
    ))
}

async fn live_blocks(rex_session: &str) -> Result<Vec<LiveBlock>, Error> {
    let blocks = blocks(rex_session).await?;
    let found = nanocode_sync::try_join_in_order(blocks.iter().filter(|b| b.is_terminal()).map(
        |block| async move {
            live_session_ids(rex_session, &block.block_id)
                .await
                .map(|ids| (block, ids))
        },
    ))
    .await?;
    if found.iter().all(|(_, ids)| ids.is_empty()) {
        return Ok(Vec::new());
    }
    let windows = windows(rex_session).await?;
    found
        .into_iter()
        .filter(|(_, ids)| !ids.is_empty())
        .map(|(block, session_ids)| {
            let window = windows
                .iter()
                .find(|w| Some(w.window_id.as_str()) == block.window_id.as_deref())
                .ok_or_else(|| Error::MissingWindow(block.block_id.clone()))?;
            Ok(LiveBlock {
                block: block.block_id.clone(),
                window: window.label.clone(),
                rex_session: rex_session.to_owned(),
                session_ids,
            })
        })
        .collect()
}

async fn block_call<T: DeserializeOwned>(
    rex_session: &str,
    block: &str,
    method: &str,
) -> Result<T, Error> {
    json(&[
        "block",
        "call",
        "--session",
        rex_session,
        "-b",
        block,
        method,
    ])
    .await
}

async fn live_session_ids(rex_session: &str, block: &str) -> Result<Vec<String>, Error> {
    #[derive(Deserialize)]
    struct ProgramStatus {
        app: Option<String>,
        owner: Option<Owner>,
    }
    #[derive(Deserialize)]
    struct TerminalProcess {
        child: Option<Owner>,
        foreground: Option<Owner>,
        ancestors: Option<Vec<Owner>>,
    }
    #[derive(Deserialize)]
    struct ResumeRecord {
        owner: Owner,
        command: Vec<String>,
    }
    let status: Records<ProgramStatus> = block_call(rex_session, block, "program_status").await?;
    let mut owners: Vec<_> = status
        .records
        .into_iter()
        .filter(|r| r.app.as_deref() == Some("nanocode"))
        .filter_map(|r| r.owner)
        .collect();
    if owners.is_empty() {
        return Ok(Vec::new());
    }
    let process: TerminalProcess = block_call(rex_session, block, "process").await?;
    owners.retain(|owner| {
        process
            .child
            .iter()
            .chain(&process.foreground)
            .chain(process.ancestors.iter().flatten())
            .any(|p| p == owner)
    });
    if owners.is_empty() {
        return Ok(Vec::new());
    }
    let resume: Records<ResumeRecord> =
        block_call(rex_session, block, "program_resume_records").await?;
    Ok(resume
        .records
        .into_iter()
        .filter(|r| owners.contains(&r.owner))
        .filter_map(|r| match r.command.as_slice() {
            [_, flag, id, ..] if flag == "--resume" => Some(id.clone()),
            _ => None,
        })
        .collect())
}

pub(crate) async fn focus_live_session(
    current: &str,
    session_id: &str,
) -> Result<Option<String>, Error> {
    let live = live_sessions().await?;
    let Some(target) = live
        .0
        .into_iter()
        .find(|live| live.block != current && live.session_ids.iter().any(|id| id == session_id))
    else {
        return Ok(None);
    };
    run(&["focus", "--session", &target.rex_session, &target.block]).await?;
    Ok(Some(target.window))
}
