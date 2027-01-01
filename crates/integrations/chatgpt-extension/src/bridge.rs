use crate::{
    EDGE_EXTENSION_ID, EDGE_ORIGIN, EXTENSION_ID, Error, ExtensionLink, HOST_NAME, ORIGIN,
    browsers::{browser_dirs, read_json},
    cached_default_browser, chatgpt_installed, extension_enabled, manifest_path,
};
use nanocode_digest::Sha256;
use nanocode_platform::{Committed, Revisioned, sleep, spawn_blocking};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashSet},
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Weak,
    time::{Duration, SystemTime},
};

const EXECUTABLE: u32 = 0o700;
const PRIVATE: u32 = 0o600;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Registration {
    pub root: PathBuf,
    pub original: Option<String>,
    #[serde(default, rename = "auto")]
    pub automatic: bool,
}

#[derive(Serialize, Deserialize)]
struct Released {
    released: Registration,
}

enum Stored {
    Live(Registration),
    Released(Registration),
}

#[derive(Clone, Debug)]
pub struct Upstream {
    pub executable: Option<PathBuf>,
    pub origins: Value,
}

#[derive(Clone, Debug)]
pub struct Launch {
    pub root: PathBuf,
    pub manifest: PathBuf,
    pub registered: SystemTime,
    pub started: Option<(SystemTime, String)>,
}

pub enum Choice {
    Proxied(&'static str),
    Released(&'static str),
    Failed(&'static str, String),
}

#[derive(Clone, Copy, Debug)]
pub enum Noticed<'a> {
    Proxied(&'static str),
    Released(&'static str),
    Failed(&'static str, &'a str),
    Waiting(&'a str),
    Repaired(usize),
    Unrepaired(&'a str),
    Broken(&'a str),
}

#[derive(Clone, Debug)]
pub struct Launcher {
    environment: Vec<(String, PathBuf)>,
    program: PathBuf,
    arguments: Vec<String>,
}

impl Launcher {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            environment: Vec::new(),
            program: program.into(),
            arguments: Vec::new(),
        }
    }

    #[must_use]
    pub fn env(mut self, name: impl Into<String>, value: impl Into<PathBuf>) -> Self {
        self.environment.push((name.into(), value.into()));
        self
    }

    #[must_use]
    pub fn arg(mut self, argument: impl Into<String>) -> Self {
        self.arguments.push(argument.into());
        self
    }

    pub fn install(&self, path: &Path) -> Result<(), Error> {
        write_file(path, self.script(&[])?.as_bytes(), EXECUTABLE, true)
    }

    fn script(&self, tail: &[&Path]) -> Result<String, Error> {
        let quote = |text: &str| -> Result<String, Error> {
            if text.chars().any(char::is_control) {
                return Err("host paths must be UTF-8 without control characters".into());
            }
            Ok(format!("'{}'", text.replace('\'', "'\\''")))
        };
        let path = |p: &Path| -> Result<String, Error> {
            quote(
                p.to_str()
                    .ok_or("host paths must be UTF-8 without control characters")?,
            )
        };
        let mut script = String::from("#!/bin/sh\n");
        for (name, value) in &self.environment {
            let mut chars = name.chars();
            if !chars
                .next()
                .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
                || !chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
            {
                return Err(format!("invalid launcher environment variable {name:?}").into());
            }
            script.push_str(&format!("{name}={} ", path(value)?));
        }
        script.push_str(&format!("exec {}", path(&self.program)?));
        for argument in &self.arguments {
            let bare = !argument.is_empty()
                && argument
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./=:,@%+".contains(c));
            script.push(' ');
            if bare {
                script.push_str(argument);
            } else {
                script.push_str(&quote(argument)?);
            }
        }
        for argument in tail {
            script.push(' ');
            script.push_str(&path(argument)?);
        }
        script.push_str(" \"$@\"\n");
        Ok(script)
    }
}

#[derive(Clone, Debug)]
pub struct Bridge {
    base: PathBuf,
    state: PathBuf,
    launcher: Option<Launcher>,
    description: String,
    pub(crate) owner: String,
    pub(crate) namespace: String,
    pub(crate) alternative: Option<String>,
}

pub fn host_path(root: &Path) -> PathBuf {
    manifest_path(root, HOST_NAME)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn random_hex() -> Result<String, Error> {
    let mut random = [0u8; 16];
    nanocode_platform::fill_random(&mut random).map_err(|_| "cannot generate random bytes")?;
    Ok(hex(&random))
}

pub(crate) fn started_path(record: &Path) -> PathBuf {
    record.with_extension("started")
}

pub(crate) fn random_prefix(namespace: &str) -> Result<String, Error> {
    Ok(format!("{namespace}:{}:", random_hex()?))
}

fn has_official_origin(value: &Value) -> bool {
    value["allowed_origins"].as_array().is_some_and(|origins| {
        origins
            .iter()
            .any(|origin| origin == ORIGIN || origin == EDGE_ORIGIN)
    })
}

fn ours_manifest(path: &Path, launcher: &Path) -> Option<Value> {
    if !fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file()) {
        return None;
    }
    read_json(path).filter(|value| {
        value["name"] == HOST_NAME
            && value["path"] == launcher.to_string_lossy().as_ref()
            && has_official_origin(value)
    })
}

fn write_file(path: &Path, bytes: &[u8], mode: u32, replace: bool) -> Result<(), Error> {
    let name = path
        .file_name()
        .ok_or("a written path must name a file")?
        .to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.{}.tmp", random_hex()?));
    let wrote = (|| -> Result<(), Error> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        Ok(())
    })();
    if let Err(error) = wrote {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    let placed = if replace {
        fs::rename(&tmp, path)
    } else {
        let res = fs::hard_link(&tmp, path);
        let _ = fs::remove_file(&tmp);
        res
    };
    if replace && placed.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    Ok(placed?)
}

fn removed(path: &Path) -> Result<(), Error> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn read_regular_file(path: &Path, not_regular: &str) -> Result<Option<String>, Error> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Ok(Some(fs::read_to_string(path)?)),
        Ok(_) => Err(not_regular.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn official(bytes: &[u8]) -> Result<(PathBuf, Value), Error> {
    let value: Value = serde_json::from_slice(bytes)?;
    let executable = PathBuf::from(
        value["path"]
            .as_str()
            .ok_or("OpenAI host has no executable")?,
    );
    let meta = fs::metadata(&executable)?;
    if value["name"] != HOST_NAME
        || value["type"] != "stdio"
        || !has_official_origin(&value)
        || !executable.is_absolute()
        || !meta.is_file()
        || meta.permissions().mode() & 0o111 == 0
    {
        return Err("OpenAI host is not a usable official-extension stdio host".into());
    }
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(&executable)
            .status()?;
        let details = std::process::Command::new("/usr/bin/codesign")
            .args(["-dv", "--verbose=4"])
            .arg(&executable)
            .output()?;
        let stderr = String::from_utf8_lossy(&details.stderr);
        if !status.success()
            || !details.status.success()
            || !stderr
                .lines()
                .any(|line| line == "TeamIdentifier=2DC432GLL2")
            || !stderr
                .lines()
                .any(|line| line == "Identifier=extension-host")
        {
            return Err("native host is not the OpenAI-signed extension host".into());
        }
    }
    Ok((executable, value["allowed_origins"].clone()))
}

fn ago(time: SystemTime, now: SystemTime) -> String {
    match now
        .duration_since(time)
        .map_or(0, |elapsed| elapsed.as_secs())
    {
        s @ 0..120 => format!("{s} s ago"),
        s @ 120..7200 => format!("{} min ago", s / 60),
        s => format!("{} h ago", s / 3600),
    }
}

impl Bridge {
    pub fn new(base: impl Into<PathBuf>, state: impl Into<PathBuf>) -> Self {
        Self {
            base: base.into(),
            state: state.into(),
            launcher: None,
            description: "nanocode proxy for the original ChatGPT host".into(),
            owner: "nanocode".into(),
            namespace: "nanocode".into(),
            alternative: None,
        }
    }

    #[must_use]
    pub fn launcher(mut self, launcher: Launcher) -> Self {
        self.launcher = Some(launcher);
        self
    }

    #[must_use]
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    #[must_use]
    pub fn owner(mut self, owner: impl Into<String>) -> Self {
        self.owner = owner.into();
        self
    }

    #[must_use]
    pub fn namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = namespace.into();
        self
    }

    #[must_use]
    pub fn alternative(mut self, alternative: impl Into<String>) -> Self {
        self.alternative = Some(alternative.into());
        self
    }

    pub fn base(&self) -> &Path {
        &self.base
    }

    pub fn state(&self) -> &Path {
        &self.state
    }

    pub fn manifest_description(&self) -> &str {
        &self.description
    }

    pub fn browsers(&self) -> Vec<(&'static str, PathBuf)> {
        browser_dirs(&self.base)
    }

    pub fn browser_root(&self, browser: &str) -> Result<PathBuf, Error> {
        let root = if Path::new(browser).is_absolute() {
            PathBuf::from(browser)
        } else {
            self.browsers()
                .into_iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(browser))
                .map(|(_, path)| path)
                .ok_or_else(|| {
                    format!(
                        "unknown browser {browser:?}; use a browser name or an absolute Chromium data directory"
                    )
                })?
        };
        fs::canonicalize(&root).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => format!(
                "{browser} has no data directory at {}: it is not installed for this user, or it has not been opened yet",
                root.display()
            )
            .into(),
            _ => format!("{browser}'s data directory {}: {error}", root.display()).into(),
        })
    }

    fn paths(&self, root: &Path) -> Result<(PathBuf, PathBuf), Error> {
        let key = hex(&Sha256::digest(
            root.to_str()
                .ok_or("browser path must be UTF-8")?
                .as_bytes(),
        ));
        Ok((
            self.state.join(format!("chatgpt-{key}.json")),
            self.state.join(format!("chatgpt-{key}.sh")),
        ))
    }

    pub fn record_path(&self, root: &Path) -> Result<PathBuf, Error> {
        Ok(self.paths(root)?.0)
    }

    pub fn launcher_path(&self, root: &Path) -> Result<PathBuf, Error> {
        Ok(self.paths(root)?.1)
    }

    pub fn declined_path(&self, root: &Path) -> Result<PathBuf, Error> {
        Ok(self.record_path(root)?.with_extension("off"))
    }

    pub fn roots(&self) -> Vec<(&'static str, PathBuf)> {
        let mut seen = HashSet::new();
        self.browsers()
            .into_iter()
            .filter_map(|(name, dir)| fs::canonicalize(dir).ok().map(|root| (name, root)))
            .filter(|(_, root)| root.is_dir() && seen.insert(root.clone()))
            .collect()
    }

    pub fn registration(&self, root: &Path) -> Result<Registration, Error> {
        self.read_record(&self.paths(root)?.0)
    }

    pub fn save_registration(&self, registration: &Registration) -> Result<(), Error> {
        let path = self.paths(&registration.root)?.0;
        let bytes = serde_json::to_vec(registration)?;
        loop {
            let (revision, _) = self.record_at(&path)?;
            if commit_record(&path, revision, &bytes)? {
                return Ok(());
            }
        }
    }

    pub fn release(&self, root: &Path) -> Result<bool, Error> {
        self.uninstall_one(&self.paths(root)?.0)
    }

    pub fn write_private(&self, path: &Path, bytes: &[u8]) -> Result<(), Error> {
        write_file(path, bytes, PRIVATE, true)
    }

    pub fn proxy(&self, browser: &str) -> Result<PathBuf, Error> {
        let root = self.browser_root(browser)?;
        let path = self.install(&root, browser, false)?;
        let _ = fs::remove_file(self.declined_path(&root)?);
        Ok(path)
    }

    pub fn decline(&self, browser: &str) -> Result<(), Error> {
        let root = self.browser_root(browser)?;
        let declined = self.declined_path(&root)?;
        if !self.state.is_dir() {
            return Ok(());
        }
        self.release(&root)?;
        self.write_private(&declined, b"{}")
    }

    fn records(&self) -> Result<Vec<PathBuf>, Error> {
        let mut result = BTreeSet::new();
        for entry in fs::read_dir(&self.state)? {
            let name = entry?.file_name();
            let name = name.to_string_lossy();
            let record = name
                .rsplit_once('.')
                .filter(|(_, rev)| !rev.is_empty() && rev.bytes().all(|b| b.is_ascii_digit()))
                .map_or(&*name, |(record, _)| record);
            if record.starts_with("chatgpt-") && record.ends_with(".json") {
                result.insert(self.state.join(record));
            }
        }
        Ok(result.into_iter().collect())
    }

    fn stored_at(&self, path: &Path) -> Result<(u64, Option<Stored>), Error> {
        let revision = Revisioned::new(path).read()?;
        let stored = match revision.bytes {
            None => None,
            Some(bytes) => Some(match serde_json::from_slice::<Released>(&bytes) {
                Ok(Released { released }) => Stored::Released(self.checked(path, released)?),
                Err(_) => Stored::Live(self.checked(path, serde_json::from_slice(&bytes)?)?),
            }),
        };
        Ok((revision.number, stored))
    }

    fn record_at(&self, path: &Path) -> Result<(u64, Option<Registration>), Error> {
        let (revision, stored) = self.stored_at(path)?;
        Ok((
            revision,
            match stored {
                Some(Stored::Live(registration)) => Some(registration),
                _ => None,
            },
        ))
    }

    fn live_or_withdraw(&self, path: &Path) -> Result<Option<(u64, Registration)>, Error> {
        let (revision, stored) = self.stored_at(path)?;
        match stored {
            None => Ok(None),
            Some(Stored::Released(record)) => {
                self.withdraw(&record)?;
                Ok(None)
            }
            Some(Stored::Live(record)) => Ok(Some((revision, record))),
        }
    }

    fn checked(&self, path: &Path, registration: Registration) -> Result<Registration, Error> {
        if !registration.root.is_absolute()
            || fs::canonicalize(&registration.root)? != registration.root
            || self.paths(&registration.root)?.0 != path
        {
            return Err("ChatGPT registration does not match its browser directory".into());
        }
        Ok(registration)
    }

    fn read_record(&self, path: &Path) -> Result<Registration, Error> {
        self.record_at(path)?
            .1
            .ok_or_else(|| format!("no ChatGPT registration at {}", path.display()).into())
    }

    pub(crate) fn owns(&self, manifest: &Path, launcher: &Path) -> bool {
        ours_manifest(manifest, launcher)
            .is_some_and(|value| value["description"] == self.description.as_str())
    }

    fn write_launcher(&self, launcher: &Path, manifest: &Path, root: &Path) -> Result<(), Error> {
        let script = self
            .launcher
            .as_ref()
            .ok_or("no launcher is configured for the ChatGPT host")?
            .script(&[manifest, root])?;
        if fs::symlink_metadata(launcher)
            .is_ok_and(|meta| meta.file_type().is_file() && meta.permissions().mode() & 0o111 != 0)
            && fs::read(launcher).is_ok_and(|bytes| bytes == script.as_bytes())
        {
            return Ok(());
        }
        write_file(launcher, script.as_bytes(), EXECUTABLE, true)
    }

    fn write_manifest(
        &self,
        path: &Path,
        launcher: &Path,
        origins: Value,
        replace: bool,
    ) -> Result<(), Error> {
        let manifest = json!({
            "name": HOST_NAME,
            "description": self.description,
            "path": launcher,
            "type": "stdio",
            "allowed_origins": origins,
        });
        let mut bytes = serde_json::to_string_pretty(&manifest)?.into_bytes();
        bytes.push(b'\n');
        write_file(path, &bytes, PRIVATE, replace)
    }

    pub fn upstream(&self, root: &Path) -> Result<Upstream, Error> {
        self.upstream_of(&self.registration(root)?)
    }

    pub(crate) fn upstream_of(&self, record: &Registration) -> Result<Upstream, Error> {
        let original = match record.original {
            Some(ref original) => Some(original.clone()),
            None => self.chrome_original()?,
        };
        match original {
            Some(bytes) => {
                let (executable, origins) = official(bytes.as_bytes())?;
                Ok(Upstream {
                    executable: Some(executable),
                    origins,
                })
            }
            None => Ok(Upstream {
                executable: None,
                origins: json!([ORIGIN, EDGE_ORIGIN]),
            }),
        }
    }

    fn chrome_original(&self) -> Result<Option<String>, Error> {
        let chrome = self
            .browsers()
            .into_iter()
            .find(|(name, _)| *name == "Chrome")
            .ok_or("Chrome's data directory is unknown")?
            .1;
        let chrome = match fs::canonicalize(chrome) {
            Ok(chrome) => chrome,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let (backup, launcher) = self.paths(&chrome)?;
        let bytes = if backup.exists() {
            let Some(bytes) = self.read_record(&backup)?.original else {
                return Ok(None);
            };
            bytes
        } else {
            let path = host_path(&chrome);
            if ours_manifest(&path, &launcher).is_some() {
                return Err("Chrome's original host registration was not saved".into());
            }
            match fs::read_to_string(path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            }
        };
        official(bytes.as_bytes())?;
        Ok(Some(bytes))
    }

    fn reconcile_one(&self, record_path: &Path) -> Result<bool, Error> {
        let record = loop {
            let Some((revision, mut record)) = self.live_or_withdraw(record_path)? else {
                return Ok(false);
            };
            let (path, launcher) = (host_path(&record.root), self.paths(&record.root)?.1);
            let current =
                read_regular_file(&path, "ChatGPT native-host manifest is not a regular file")?;
            if current.is_some() && self.owns(&path, &launcher) {
                self.write_launcher(&launcher, &path, &record.root)?;
                return Ok(false);
            }
            let replaced = current.is_some();
            if let Some(ref bytes) = current {
                official(bytes.as_bytes())?;
                if record.original.as_deref() != Some(bytes) {
                    record.original = Some(bytes.clone());
                    if !commit_record(record_path, revision, &serde_json::to_vec(&record)?)? {
                        continue;
                    }
                }
            }
            let upstream = self.upstream_of(&record)?;
            self.write_launcher(&launcher, &path, &record.root)?;
            self.write_manifest(&path, &launcher, upstream.origins, replaced)?;
            break record;
        };
        if self.record_at(record_path)?.1.is_none() {
            self.withdraw(&record)?;
            return Ok(false);
        }
        Ok(true)
    }

    fn withdraw(&self, record: &Registration) -> Result<(), Error> {
        let (path, launcher) = (host_path(&record.root), self.paths(&record.root)?.1);
        if self.owns(&path, &launcher) {
            match record
                .original
                .clone()
                .or_else(|| self.chrome_original().ok().flatten())
            {
                Some(original) => write_file(&path, original.as_bytes(), PRIVATE, true)?,
                None => removed(&path)?,
            }
        }
        removed(&launcher)
    }

    pub fn install(&self, root: &Path, browser: &str, automatic: bool) -> Result<PathBuf, Error> {
        if !cfg!(target_os = "macos") {
            return Err("experimental ChatGPT proxying requires macOS".into());
        }
        let root = root.to_path_buf();
        if !chatgpt_installed(&root)? {
            return Err(format!(
                "the official ChatGPT extension ({EXTENSION_ID} or {EDGE_EXTENSION_ID}) is not installed in {browser}"
            )
            .into());
        }
        let path = host_path(&root);
        let hosts = path.parent().ok_or("invalid native-host path")?;
        fs::create_dir_all(hosts)?;
        if fs::canonicalize(hosts)?.parent() != Some(fs::canonicalize(&root)?.as_path()) {
            return Err("browser native-host directory must not redirect elsewhere".into());
        }
        let (record_path, launcher) = self.paths(&root)?;
        loop {
            let (revision, record) = self.record_at(&record_path)?;
            let record = match record {
                None => {
                    let original =
                        read_regular_file(&path, "native-host manifest is not a regular file")?;
                    if let Some(ref bytes) = original {
                        official(bytes.as_bytes())?;
                    }
                    let registration = Registration {
                        root: root.clone(),
                        original,
                        automatic,
                    };
                    if registration.original.is_none() {
                        self.upstream_of(&registration)?;
                    }
                    registration
                }
                Some(mut record) => {
                    if ours_manifest(&path, &launcher).is_none() && path.exists() {
                        official(&fs::read(&path)?)?;
                    }
                    if automatic || !record.automatic {
                        break;
                    }
                    record.automatic = false;
                    record
                }
            };
            if commit_record(&record_path, revision, &serde_json::to_vec(&record)?)? {
                break;
            }
        }
        self.reconcile_one(&record_path)?;
        Ok(path)
    }

    fn uninstall_one(&self, record_path: &Path) -> Result<bool, Error> {
        let record = loop {
            let Some((revision, record)) = self.live_or_withdraw(record_path)? else {
                return Ok(false);
            };
            let (path, launcher) = (host_path(&record.root), self.paths(&record.root)?.1);
            if ours_manifest(&path, &launcher)
                .is_some_and(|value| value["description"] != self.description.as_str())
            {
                return Err(format!(
                    "{}'s registration changed; refusing to restore over it",
                    self.owner
                )
                .into());
            }
            let released = Released { released: record };
            if commit_record(record_path, revision, &serde_json::to_vec(&released)?)? {
                break released.released;
            }
        };
        self.withdraw(&record)?;
        removed(&started_path(record_path))?;
        Ok(true)
    }

    pub fn uninstall_all(&self) -> Result<(), Error> {
        if !self.state.is_dir() {
            return Ok(());
        }
        for record in self.records()? {
            self.uninstall_one(&record)?;
        }
        Ok(())
    }

    pub fn launches(&self) -> Vec<Launch> {
        self.records()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|record_path| {
                let record = self.read_record(&record_path).ok()?;
                let manifest = host_path(&record.root);
                let registered = fs::metadata(&manifest).and_then(|m| m.modified()).ok()?;
                let marker = started_path(&record_path);
                let started = fs::metadata(&marker)
                    .and_then(|m| m.modified())
                    .ok()
                    .filter(|started| *started >= registered)
                    .map(|started| (started, fs::read_to_string(&marker).unwrap_or_default()));
                Some(Launch {
                    root: record.root,
                    manifest,
                    registered,
                    started,
                })
            })
            .collect()
    }

    pub fn not_started(&self) -> Vec<String> {
        let names = self.roots();
        let now = SystemTime::now();
        self.launches()
            .into_iter()
            .filter_map(|launch| {
                let name = names
                    .iter()
                    .find(|(_, root)| *root == launch.root)
                    .map_or_else(
                        || launch.root.display().to_string(),
                        |(name, _)| (*name).to_owned(),
                    );
                match launch.started {
                    None => Some(format!(
                        "{name} has not started {}'s ChatGPT connector since it was registered {} ({}). The ChatGPT extension there is off, has not restarted since, or {name} does not load it from that folder: check the extension is on in {name}'s extensions page, quit and reopen {name}, and read the extension's service worker console for a native messaging error",
                        self.owner,
                        ago(launch.registered, now),
                        launch.manifest.display()
                    )),
                    Some((launched, error)) if !error.trim().is_empty() => Some(format!(
                        "{name} started {}'s ChatGPT connector {}, and it stopped: {}",
                        self.owner,
                        ago(launched, now),
                        error.trim()
                    )),
                    Some(_) => None,
                }
            })
            .collect()
    }

    pub fn choose(&self, preferred: &[&str], default: Option<&str>) -> Vec<Choice> {
        let mut choices = Vec::new();
        let browsers = self.roots();
        let record = |root: &Path| self.registration(root).ok();
        let elsewhere = browsers.iter().any(|(_, root)| {
            preferred
                .iter()
                .any(|id| extension_enabled(root, id).unwrap_or(false))
        });
        let explicit = browsers
            .iter()
            .any(|(_, root)| record(root).is_some_and(|r| !r.automatic));
        let mut chosen = None;
        if !elsewhere && !explicit {
            let mut order: Vec<_> = browsers.iter().collect();
            order.sort_by_key(|(name, _)| Some(*name) != default);
            for (name, root) in order {
                if record(root).is_some_and(|r| r.automatic) {
                    chosen = Some(root.clone());
                    break;
                }
                let ready = (|| -> Result<bool, Error> {
                    Ok(!self.declined_path(root)?.exists() && chatgpt_installed(root)?)
                })();
                match ready {
                    Ok(true) => match self.install(root, name, true) {
                        Ok(_) => {
                            choices.push(Choice::Proxied(name));
                            chosen = Some(root.clone());
                            break;
                        }
                        Err(error) => choices.push(Choice::Failed(name, error.to_string())),
                    },
                    Ok(false) => {}
                    Err(error) => choices.push(Choice::Failed(name, error.to_string())),
                }
            }
        }
        for (name, root) in &browsers {
            if record(root).is_some_and(|r| r.automatic)
                && chosen.as_deref() != Some(root.as_path())
            {
                match self.release(root) {
                    Ok(_) => choices.push(Choice::Released(name)),
                    Err(error) => choices.push(Choice::Failed(name, error.to_string())),
                }
            }
        }
        choices
    }

    pub fn reconcile_all(&self) -> Result<usize, Error> {
        if !self.state.is_dir() {
            return Ok(0);
        }
        let (mut repaired, mut failure) = (0, None);
        for record in self.records()? {
            match self.reconcile_one(&record) {
                Ok(true) => repaired += 1,
                Ok(false) => {}
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        failure.map_or(Ok(repaired), Err)
    }
}

pub(crate) fn live_record(path: &Path) -> bool {
    Revisioned::new(path).read().is_ok_and(|revision| {
        revision
            .bytes
            .is_some_and(|bytes| serde_json::from_slice::<Registration>(&bytes).is_ok())
    })
}

fn commit_record(path: &Path, expected: u64, bytes: &[u8]) -> Result<bool, Error> {
    Ok(matches!(
        Revisioned::new(path).commit(expected, bytes)?,
        Committed::Landed(_)
    ))
}

#[derive(Clone, Debug)]
pub struct Watch {
    bridge: Bridge,
    home: PathBuf,
    preferred: Vec<String>,
    every: Duration,
    choosing: u64,
}

impl Watch {
    pub fn new(bridge: Bridge, home: impl Into<PathBuf>, preferred: &[&str]) -> Self {
        Self {
            bridge,
            home: home.into(),
            preferred: preferred.iter().map(|id| (*id).to_owned()).collect(),
            every: Duration::from_secs(3),
            choosing: 10,
        }
    }

    #[must_use]
    pub const fn every(mut self, every: Duration) -> Self {
        self.every = every;
        self
    }

    #[must_use]
    pub const fn choosing(mut self, rounds: u64) -> Self {
        self.choosing = if rounds == 0 { 1 } else { rounds };
        self
    }

    pub async fn run(
        self,
        link: Weak<ExtensionLink>,
        mut unavailable: impl FnMut(&[String], &[String]) -> Option<String> + Send,
        mut noticed: impl FnMut(Noticed<'_>) + Send,
    ) {
        let (mut last, mut seen, mut round) = (None::<String>, HashSet::new(), 0u64);
        while let Some(alive) = link.upgrade() {
            let choose = round.is_multiple_of(self.choosing);
            round = round.wrapping_add(1);
            let (bridge, home, preferred) = (
                self.bridge.clone(),
                self.home.clone(),
                self.preferred.clone(),
            );
            let checked = spawn_blocking(move || {
                let choices = if choose && cfg!(target_os = "macos") && bridge.state().is_dir() {
                    let preferred: Vec<&str> = preferred.iter().map(String::as_str).collect();
                    bridge.choose(&preferred, cached_default_browser(&home))
                } else {
                    Vec::new()
                };
                let waiting = if choose {
                    bridge.not_started()
                } else {
                    Vec::new()
                };
                let repaired = bridge.reconcile_all().map_err(|error| error.to_string());
                (choices, waiting, repaired)
            });
            match checked.await {
                Err(error) => noticed(Noticed::Broken(&error.to_string())),
                Ok((choices, waiting, repaired)) => {
                    if choose {
                        let failed: Vec<String> = choices
                            .iter()
                            .filter_map(|choice| match choice {
                                Choice::Failed(name, error) => Some(format!("{name}: {error}")),
                                _ => None,
                            })
                            .collect();
                        for reason in &waiting {
                            if seen.insert(reason.clone()) {
                                noticed(Noticed::Waiting(reason));
                            }
                        }
                        alive.set_unavailable(unavailable(&failed, &waiting));
                    }
                    for choice in &choices {
                        match choice {
                            Choice::Proxied(name) => noticed(Noticed::Proxied(name)),
                            Choice::Released(name) => noticed(Noticed::Released(name)),
                            Choice::Failed(name, error)
                                if seen.insert(format!("{name}: {error}")) =>
                            {
                                noticed(Noticed::Failed(name, error));
                            }
                            Choice::Failed(..) => {}
                        }
                    }
                    match repaired {
                        Ok(repaired) => {
                            last = None;
                            if repaired > 0 {
                                noticed(Noticed::Repaired(repaired));
                            }
                        }
                        Err(error) if last.as_ref() != Some(&error) => {
                            noticed(Noticed::Unrepaired(&error));
                            last = Some(error);
                        }
                        Err(_) => {}
                    }
                }
            }
            drop(alive);
            sleep(self.every).await;
        }
    }
}
