use std::{
    env,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub struct Split {
    backend: Backend,
    executable: PathBuf,
}

enum Backend {
    Neovim(OsString),
    Rex(String),
    Tmux(Option<OsString>),
    Zellij,
    WezTerm(OsString),
    WindowsTerminal(bool),
    Iterm,
    AppleTerminal,
    MacApp(&'static str, &'static [&'static str]),
    Window(&'static str, &'static [&'static str]),
}

const REX: &str = if cfg!(windows) { "rex.exe" } else { "rex" };

const MAC_APPS: [(&str, &str, &[&str]); 3] = [
    ("ghostty", "Ghostty.app", &["-e"]),
    ("kitty", "kitty.app", &[]),
    ("wezterm", "WezTerm.app", &["start", "--"]),
];

const WINDOWS: [(&str, &str, &[&str]); 10] = [
    ("ghostty", "ghostty", &["-e"]),
    ("kitty", "kitty", &["--detach"]),
    ("wezterm", "wezterm", &["start", "--"]),
    ("alacritty", "alacritty", &["-e"]),
    ("gnome", "gnome-terminal", &["--"]),
    ("konsole", "konsole", &["-e"]),
    ("foot", "footclient", &[]),
    ("foot", "foot", &[]),
    ("xterm", "xterm", &["-e"]),
    ("", "x-terminal-emulator", &["-e"]),
];

const ITERM_SCRIPT: &str = r#"on run argv
tell application "iTerm2"
    tell current session of current window
        split vertically with same profile command (item 1 of argv)
    end tell
end tell
end run"#;

const TERMINAL_SCRIPT: &str = r#"on run argv
tell application "Terminal"
    activate
    do script (item 1 of argv)
end tell
end run"#;

impl Split {
    pub fn detect() -> Result<Self, String> {
        let executable = env::current_exe()
            .map_err(|error| format!("could not locate the nanocode executable: {error}"))?;
        Ok(Self {
            backend: detect()?,
            executable,
        })
    }

    pub fn launch(
        &self,
        session: &str,
        family: &nanocode::HarnessFamily,
        home: &Path,
        workspace: &Path,
    ) -> Result<&'static str, String> {
        let arguments = [
            self.executable.as_os_str(),
            OsStr::new("--home"),
            home.as_os_str(),
            OsStr::new("-C"),
            workspace.as_os_str(),
            OsStr::new("--harness"),
            OsStr::new(family.as_str()),
            OsStr::new("resume"),
            OsStr::new(session),
        ]
        .map(OsString::from);
        let shell = || shell_command(&arguments);
        let (program, mut command, wait, append): (&str, Vec<OsString>, bool, bool) =
            match &self.backend {
                Backend::Neovim(address) => (
                    "nvim",
                    crate::nvim::split_arguments(address, &arguments)?,
                    true,
                    false,
                ),
                Backend::Rex(block) => {
                    if arguments.iter().any(|arg| arg.to_str().is_none()) {
                        return Err("Rex requires UTF-8 paths".to_owned());
                    }
                    let mut cmd = words(&[
                        "--autostart=false",
                        "split",
                        "--session",
                        block,
                        "--block",
                        block,
                        "--split=right",
                        "--focus=false",
                        "--shell=none",
                        "--cwd",
                    ]);
                    cmd.extend([workspace.as_os_str().into(), "--".into()]);
                    (REX, cmd, true, true)
                }
                Backend::Tmux(pane) => {
                    let mut cmd = words(&["split-window", "-d", "-h"]);
                    if let Some(pane) = pane {
                        cmd.extend([OsString::from("-t"), pane.clone()]);
                    }
                    cmd.push(shell()?);
                    ("tmux", cmd, true, false)
                }
                Backend::Zellij => (
                    "zellij",
                    words(&[
                        "action",
                        "new-pane",
                        "--direction",
                        "right",
                        "--close-on-exit",
                        "--",
                    ]),
                    true,
                    true,
                ),
                Backend::WezTerm(pane) => {
                    let mut cmd = words(&["cli", "split-pane", "--right", "--pane-id"]);
                    cmd.extend([pane.clone(), OsString::from("--")]);
                    ("wezterm", cmd, true, true)
                }
                Backend::WindowsTerminal(pane) => (
                    "wt.exe",
                    words(if *pane {
                        &["-w", "0", "split-pane", "-V"]
                    } else {
                        &["-w", "new", "new-tab"]
                    }),
                    true,
                    true,
                ),
                Backend::Iterm => (
                    "/usr/bin/osascript",
                    vec!["-e".into(), ITERM_SCRIPT.into(), shell()?],
                    true,
                    false,
                ),
                Backend::AppleTerminal => (
                    "/usr/bin/osascript",
                    vec!["-e".into(), TERMINAL_SCRIPT.into(), shell()?],
                    true,
                    false,
                ),
                Backend::MacApp(app, prefix) => {
                    let mut cmd = words(&["-na", app, "--args"]);
                    cmd.extend(prefix.iter().map(OsString::from));
                    ("open", cmd, true, true)
                }
                Backend::Window(program, prefix) => (program, words(prefix), false, true),
            };
        if append {
            command.extend(arguments);
        }
        run(program, &command, wait)?;
        Ok(self.backend.destination())
    }
}

impl Backend {
    const fn destination(&self) -> &'static str {
        match self {
            Self::Neovim(_) => "a Neovim split on the right",
            Self::Rex(_) => "a Rex pane on the right",
            Self::Tmux(_) => "a tmux pane on the right",
            Self::Zellij => "a Zellij pane on the right",
            Self::WezTerm(_) => "a WezTerm pane on the right",
            Self::WindowsTerminal(true) => "a Windows Terminal pane",
            Self::WindowsTerminal(false) => "a new Windows Terminal window",
            Self::Iterm => "an iTerm2 pane on the right",
            Self::AppleTerminal => "a new Terminal window",
            Self::MacApp(..) | Self::Window(..) => "a new terminal window",
        }
    }
}

fn detect() -> Result<Backend, String> {
    let set = |name: &str| env::var_os(name).filter(|value| !value.is_empty());
    if let Some(address) = crate::nvim::server()
        && available("nvim")
    {
        return Ok(Backend::Neovim(address));
    }
    if set("TMUX").is_some() && available("tmux") {
        return Ok(Backend::Tmux(set("TMUX_PANE")));
    }
    if (set("ZELLIJ").is_some() || set("ZELLIJ_SESSION_NAME").is_some()) && available("zellij") {
        return Ok(Backend::Zellij);
    }
    if let Some(block) = crate::rex::current_block() {
        return available(REX)
            .then_some(Backend::Rex(block))
            .ok_or_else(|| format!("Rex ({REX}) was not found on PATH"));
    }
    if crate::extras::over_ssh() {
        return Err("over SSH only Rex, tmux, or Zellij can open a sibling pane".to_owned());
    }
    if let Some(pane) = set("WEZTERM_PANE")
        && available("wezterm")
    {
        return Ok(Backend::WezTerm(pane));
    }
    if cfg!(windows) {
        return available("wt.exe")
            .then(|| Backend::WindowsTerminal(set("WT_SESSION").is_some()))
            .ok_or_else(|| "Windows Terminal (wt.exe) was not found on PATH".to_owned());
    }
    let terminal = ["TERM_PROGRAM", "TERMINAL_EMULATOR", "TERM"]
        .into_iter()
        .filter_map(set)
        .map(|value| value.to_string_lossy().to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(" ");
    if cfg!(target_os = "macos") {
        if terminal.contains("iterm") {
            return Ok(Backend::Iterm);
        }
        return Ok(MAC_APPS
            .into_iter()
            .find(|(needle, ..)| terminal.contains(needle))
            .map_or(Backend::AppleTerminal, |(_, app, prefix)| {
                Backend::MacApp(app, prefix)
            }));
    }
    if set("DISPLAY").is_none() && set("WAYLAND_DISPLAY").is_none() {
        return Err("no graphical display or terminal multiplexer is available".to_owned());
    }
    WINDOWS
        .into_iter()
        .find(|(needle, program, _)| {
            !needle.is_empty() && terminal.contains(needle) && available(program)
        })
        .or_else(|| WINDOWS.into_iter().find(|(_, p, _)| available(p)))
        .map(|(_, program, prefix)| Backend::Window(program, prefix))
        .ok_or_else(|| "no supported terminal emulator was found on PATH".to_owned())
}

fn run(name: &str, arguments: &[OsString], wait: bool) -> Result<(), String> {
    let mut command = Command::new(name);
    command
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    if !wait {
        command
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("could not start {name}: {error}"))?;
        return Ok(());
    }
    let output = command
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("could not run {name}: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(if stderr.is_empty() {
        format!("{name} exited with {}", output.status)
    } else {
        format!("{name} failed: {stderr}")
    })
}

fn shell_command(arguments: &[OsString]) -> Result<OsString, String> {
    let quoted = arguments
        .iter()
        .map(|arg| {
            arg.to_str()
                .map(|text| format!("'{}'", text.replace('\'', r"'\''")))
                .ok_or_else(|| format!("{} is not valid UTF-8", arg.to_string_lossy()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(format!("exec {}", quoted.join(" ")).into())
}

fn words(words: &[&str]) -> Vec<OsString> {
    words.iter().map(OsString::from).collect()
}

fn available(program: &str) -> bool {
    env::var_os("PATH")
        .is_some_and(|paths| env::split_paths(&paths).any(|dir| executable(&dir.join(program))))
}

#[cfg(unix)]
fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn executable(path: &Path) -> bool {
    path.is_file()
}
