use nanocode_sync::{Atom, SingleFlight};
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    os::unix::{ffi::OsStringExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, LazyLock},
};

const UNDIFFED: [&str; 4] = ["PWD", "OLDPWD", "SHLVL", "_"];
const MARK: &str = "nanocode-login-environment";
const BASH_LOGIN: &str = "shopt -s login_shell; if [ -e /etc/profile ]; then . /etc/profile; fi; if [ -e ~/.bash_profile ]; then . ~/.bash_profile; elif [ -e ~/.bash_login ]; then . ~/.bash_login; elif [ -e ~/.profile ]; then . ~/.profile; fi; [ -z \"${BASH_ENV-}${POSIXLY_CORRECT-}\" ] || exit 1; ";

#[derive(Clone, PartialEq, Eq)]
struct Fingerprint(Vec<Option<[i64; 7]>>);

struct Snapshot {
    shell: PathBuf,
    origin: HashMap<OsString, OsString>,
    child: Vec<(OsString, OsString)>,
    files: Vec<PathBuf>,
    fingerprint: Fingerprint,
}

static SNAPSHOT: LazyLock<Atom<Option<Arc<Snapshot>>>> = LazyLock::new(Atom::default);
static PROBE: LazyLock<SingleFlight<Result<Arc<Snapshot>, String>>> =
    LazyLock::new(SingleFlight::default);

pub(crate) async fn environment(
    shell: &Path,
    workdir: &Path,
    environment: &[(OsString, OsString)],
    secrets: &[(OsString, OsString)],
) -> Result<Vec<(OsString, OsString)>, String> {
    let current = SNAPSHOT
        .get()
        .as_ref()
        .clone()
        .filter(|s| s.shell == shell && fingerprint(&s.files) == s.fingerprint);
    let snapshot = match current {
        Some(snapshot) => snapshot,
        None => {
            let (shell, workdir, launched) =
                (shell.to_owned(), workdir.to_owned(), environment.to_vec());
            PROBE
                .run(|| async move {
                    nanocode_platform::spawn_task(async move {
                        let snapshot = Arc::new(probe(&shell, &workdir, launched).await?);
                        SNAPSHOT.set(Some(Arc::clone(&snapshot)));
                        Ok(snapshot)
                    })
                    .await
                    .unwrap_or_else(|error| Err(error.to_string()))
                })
                .await?
        }
    };
    Ok(snapshot.apply(environment, secrets))
}

fn undiffed(name: &OsStr) -> bool {
    UNDIFFED.iter().any(|u| name == *u)
}

impl Snapshot {
    fn apply(
        &self,
        environment: &[(OsString, OsString)],
        secrets: &[(OsString, OsString)],
    ) -> Vec<(OsString, OsString)> {
        let mut applied: Vec<_> = self
            .child
            .iter()
            .filter(|(name, _)| {
                !undiffed(name)
                    && !(self.origin.contains_key(name)
                        && !environment.iter().any(|(listed, _)| listed == name))
            })
            .cloned()
            .collect();
        for (name, value) in environment {
            let secret = secrets.iter().any(|(s, _)| s == name);
            if !secret && !undiffed(name) && self.origin.get(name) == Some(value) {
                continue;
            }
            applied.retain(|(candidate, _)| candidate != name);
            applied.push((name.clone(), value.clone()));
        }
        applied
    }
}

fn fingerprint(files: &[PathBuf]) -> Fingerprint {
    Fingerprint(
        files
            .iter()
            .map(|file| {
                let m = std::fs::metadata(file).ok()?;
                Some([
                    m.dev() as i64,
                    m.ino() as i64,
                    m.size() as i64,
                    m.mtime(),
                    m.mtime_nsec(),
                    m.ctime(),
                    m.ctime_nsec(),
                ])
            })
            .collect(),
    )
}

fn startup_files(shell: &Path, env: &HashMap<OsString, OsString>) -> Vec<PathBuf> {
    let var = |name: &str| env.get(OsStr::new(name)).map(PathBuf::from);
    let home = var("HOME");
    let mut files = match shell.file_name().and_then(OsStr::to_str) {
        Some("zsh") => {
            let dir = var("ZDOTDIR").or(home);
            let mut f = vec![PathBuf::from("/etc/zshenv")];
            f.extend(dir.as_ref().map(|d| d.join(".zshenv")));
            f.extend(["/etc/zprofile", "/etc/zlogin"].map(PathBuf::from));
            if let Some(d) = dir {
                f.extend([".zprofile", ".zlogin"].map(|n| d.join(n)));
            }
            f
        }
        Some("bash") => {
            let mut f: Vec<_> = var("BASH_ENV").into_iter().collect();
            f.extend(
                [
                    "/etc/profile",
                    "/etc/profile.d",
                    "/etc/bash.bashrc",
                    "/etc/bashrc",
                ]
                .map(PathBuf::from),
            );
            if let Some(h) = home {
                f.extend(
                    [".bash_profile", ".bash_login", ".profile", ".bashrc"].map(|n| h.join(n)),
                );
            }
            f
        }
        _ => {
            return home
                .map(|h| h.join(".profile"))
                .into_iter()
                .chain([PathBuf::from("/etc/profile")])
                .collect();
        }
    };
    if cfg!(target_os = "macos") {
        files.extend(["/etc/paths", "/etc/paths.d"].map(PathBuf::from));
    }
    files
}

async fn in_process(
    shell: &Path,
    workdir: &Path,
    launched: &[(OsString, OsString)],
    report: &str,
) -> Option<Vec<u8>> {
    if shell.file_name() != Some(OsStr::new("bash"))
        || launched
            .iter()
            .any(|(name, _)| name.as_encoded_bytes().starts_with(b"PSH_"))
    {
        return None;
    }
    let mut env = launched.to_vec();
    env.push((OsString::from("PSH_NAME"), shell.as_os_str().to_owned()));
    let out = super::embedded::output(&format!("{BASH_LOGIN}{report}"), workdir, &env).await?;
    (matches!(out.status, Ok(0)) && !out.stderr).then_some(out.stdout)
}

async fn probe(
    shell: &Path,
    workdir: &Path,
    launched: Vec<(OsString, OsString)>,
) -> Result<Snapshot, String> {
    let failed = |why: String| format!("the login shell {} {why}", shell.display());
    let mark = [b"\0", MARK.as_bytes(), b"\0"].concat();
    let found = |stdout: &[u8]| {
        stdout
            .windows(mark.len())
            .rposition(|w| w == mark)
            .map(|at| at + mark.len())
    };
    let reported = format!("printf '\\0%s\\0' {MARK}; command env -0");
    let stdout = match in_process(shell, workdir, &launched, &reported).await {
        Some(stdout) if found(&stdout).is_some() => stdout,
        _ => {
            let script = format!("printf '\\0%s\\0' {MARK}; /usr/bin/env -0");
            let output = nanocode_executor::process::Command::new(shell)
                .args(["-lc", &script])
                .current_dir(workdir)
                .env_clear()
                .envs(launched.iter().cloned())
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .process_group(0)
                .output()
                .await
                .map_err(|error| failed(format!("did not start: {error}")))?;
            if !output.status.success() {
                return Err(failed(format!(
                    "ended with {} instead of reporting its environment",
                    output.status
                )));
            }
            output.stdout
        }
    };
    let tail = found(&stdout)
        .map(|at| &stdout[at..])
        .ok_or_else(|| failed("did not report its environment".to_owned()))?;
    let child: Vec<_> = tail
        .split(|&b| b == 0)
        .filter_map(|entry| {
            let eq = entry.iter().position(|&b| b == b'=')?;
            Some((
                OsString::from_vec(entry[..eq].to_vec()),
                OsString::from_vec(entry[eq + 1..].to_vec()),
            ))
        })
        .collect();
    let reported: HashMap<_, _> = child.iter().cloned().collect();
    let files = startup_files(shell, &reported);
    Ok(Snapshot {
        shell: shell.to_owned(),
        origin: launched.into_iter().collect(),
        child,
        fingerprint: fingerprint(&files),
        files,
    })
}
