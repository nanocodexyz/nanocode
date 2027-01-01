use crate::{EDGE_EXTENSION_ID, EXTENSION_ID};
use nanocode_sync::Atom;
use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::LazyLock,
    time::SystemTime,
};

const LAUNCH_SERVICES: &str =
    "Library/Preferences/com.apple.LaunchServices/com.apple.launchservices.secure.plist";
const PREF_FILES: [&str; 2] = ["Secure Preferences", "Preferences"];

const BROWSER_TABLE: &str = "Chrome|Google/Chrome|google-chrome|com.google.chrome
Chrome Beta|Google/Chrome Beta|google-chrome-beta|com.google.chrome.beta
Chrome Dev|Google/Chrome Dev|google-chrome-unstable|com.google.chrome.dev
Chrome Canary|Google/Chrome Canary|google-chrome-canary|com.google.chrome.canary
Chrome for Testing|Google/ChromeForTesting|google-chrome-for-testing|com.google.chrome.for.testing
Chrome for Testing (spaced)|Google/Chrome for Testing|google-chrome-for-testing|
Chromium|Chromium|chromium|org.chromium.chromium
Helium|net.imput.helium|net.imput.helium|net.imput.helium
Brave|BraveSoftware/Brave-Browser|BraveSoftware/Brave-Browser|com.brave.browser
Brave Beta|BraveSoftware/Brave-Browser-Beta|BraveSoftware/Brave-Browser-Beta|com.brave.browser.beta
Brave Nightly|BraveSoftware/Brave-Browser-Nightly|BraveSoftware/Brave-Browser-Nightly|com.brave.browser.nightly
Edge|Microsoft Edge|microsoft-edge|com.microsoft.edgemac
Edge Beta|Microsoft Edge Beta|microsoft-edge-beta|com.microsoft.edgemac.beta
Edge Dev|Microsoft Edge Dev|microsoft-edge-dev|com.microsoft.edgemac.dev
Edge Canary|Microsoft Edge Canary|microsoft-edge-canary|com.microsoft.edgemac.canary
Arc|Arc/User Data|arc|company.thebrowser.browser
Opera|com.operasoftware.Opera|opera|com.operasoftware.opera
Vivaldi|Vivaldi|vivaldi|com.vivaldi.vivaldi
Vivaldi Snapshot|Vivaldi Snapshot|vivaldi-snapshot|com.vivaldi.vivaldi.snapshot";

struct DefaultBrowser {
    plist: PathBuf,
    len: u64,
    modified: SystemTime,
    browser: Option<&'static str>,
}

static DEFAULT_BROWSER: LazyLock<Atom<Option<DefaultBrowser>>> = LazyLock::new(Atom::default);

fn browser_rows() -> impl Iterator<Item = (&'static str, &'static str, &'static str, &'static str)>
{
    BROWSER_TABLE.lines().filter_map(|line| {
        let mut p = line.split('|');
        Some((p.next()?, p.next()?, p.next()?, p.next()?))
    })
}

pub(crate) fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn extension_entry(profile: &Path, file: &str, extension: &str) -> Option<Value> {
    read_json(&profile.join(file))
        .map(|v| v["extensions"]["settings"][extension].clone())
        .filter(|e| !e.is_null())
}

pub fn config_base(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support")
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".config"))
    }
}

pub fn browser_dirs(base: &Path) -> Vec<(&'static str, PathBuf)> {
    browser_rows()
        .map(|(name, mac, linux, _)| {
            (
                name,
                base.join(if cfg!(target_os = "macos") {
                    mac
                } else {
                    linux
                }),
            )
        })
        .collect()
}

pub fn profiles(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut result = Vec::new();
    if root.join("Extensions").is_dir() || root.join("Preferences").is_file() {
        result.push(root.to_path_buf());
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == "Default" || name.starts_with("Profile ") {
            result.push(entry.path());
        }
    }
    Ok(result)
}

pub fn chatgpt_installed(root: &Path) -> io::Result<bool> {
    Ok(profiles(root)?.iter().any(|p| {
        [EXTENSION_ID, EDGE_EXTENSION_ID]
            .iter()
            .any(|id| p.join("Extensions").join(id).is_dir())
    }))
}

pub fn extension_on(entry: &Value) -> bool {
    let disabled = match &entry["disable_reasons"] {
        Value::Array(reasons) => !reasons.is_empty(),
        Value::Number(reasons) => reasons.as_u64() != Some(0),
        _ => false,
    };
    !disabled && entry["state"].as_u64().unwrap_or(1) != 0
}

pub fn extension_enabled(root: &Path, extension: &str) -> io::Result<bool> {
    Ok(profiles(root)?.iter().any(|profile| {
        let mut recorded = false;
        for file in PREF_FILES {
            if let Some(entry) = extension_entry(profile, file, extension) {
                if extension_on(&entry) {
                    return true;
                }
                recorded = true;
            }
        }
        !recorded && profile.join("Extensions").join(extension).is_dir()
    }))
}

pub fn disable_reasons(root: &Path, extension: &str) -> io::Result<Vec<u64>> {
    let mut reasons = Vec::new();
    for profile in profiles(root)? {
        let Some(entry) = PREF_FILES
            .iter()
            .find_map(|f| extension_entry(&profile, f, extension))
            .filter(|e| !extension_on(e))
        else {
            continue;
        };
        let found: Vec<u64> = match &entry["disable_reasons"] {
            Value::Array(listed) => listed.iter().filter_map(Value::as_u64).collect(),
            Value::Number(mask) => mask.as_u64().map_or_else(Vec::new, |m| {
                (0..u64::BITS)
                    .map(|b| 1 << b)
                    .filter(|r| m & r != 0)
                    .collect()
            }),
            _ => Vec::new(),
        };
        for reason in found {
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        }
    }
    Ok(reasons)
}

pub fn browser_for_bundle(bundle: &str) -> Option<&'static str> {
    browser_rows()
        .find(|(_, _, _, id)| !id.is_empty() && id.eq_ignore_ascii_case(bundle))
        .map(|(name, ..)| name)
}

pub fn default_from_handlers(value: &Value) -> Option<&'static str> {
    let handlers = value["LSHandlers"].as_array()?;
    ["https", "http"].iter().find_map(|scheme| {
        handlers
            .iter()
            .find(|h| {
                h["LSHandlerURLScheme"]
                    .as_str()
                    .is_some_and(|v| v.eq_ignore_ascii_case(scheme))
            })
            .and_then(|h| h["LSHandlerRoleAll"].as_str())
            .and_then(browser_for_bundle)
    })
}

pub fn default_browser(home: &Path) -> Option<&'static str> {
    let output = Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(home.join(LAUNCH_SERVICES))
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| default_from_handlers(&serde_json::from_slice(&output.stdout).ok()?))
        .flatten()
}

pub fn cached_default_browser(home: &Path) -> Option<&'static str> {
    let plist = home.join(LAUNCH_SERVICES);
    let meta = fs::metadata(&plist).ok()?;
    let (len, modified) = (meta.len(), meta.modified().ok()?);
    if let Some(c) = DEFAULT_BROWSER.get().as_ref()
        && c.plist == plist
        && c.len == len
        && c.modified == modified
    {
        return c.browser;
    }
    let browser = default_browser(home);
    DEFAULT_BROWSER.set(Some(DefaultBrowser {
        plist,
        len,
        modified,
        browser,
    }));
    browser
}

pub fn manifest_path(root: &Path, name: &str) -> PathBuf {
    root.join("NativeMessagingHosts")
        .join(format!("{name}.json"))
}

pub fn extension_origin(extension: &str) -> String {
    format!("chrome-extension://{extension}/")
}

#[derive(Clone, Debug)]
pub struct NativeHost {
    name: String,
    description: String,
    path: PathBuf,
    origins: Vec<String>,
}

impl NativeHost {
    pub fn new(name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            name: name.into(),
            description: String::new(),
            path: path.into(),
            origins: Vec::new(),
        }
    }

    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    pub fn extension(mut self, extension: &str) -> Self {
        self.origins.push(extension_origin(extension));
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn manifest(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "path": self.path,
            "type": "stdio",
            "allowed_origins": self.origins,
        })
    }

    pub fn owns(&self, manifest: &Path) -> bool {
        Self::holder(manifest).is_some_and(|h| h == self.path)
    }

    pub fn holder(manifest: &Path) -> Option<PathBuf> {
        read_json(manifest)?["path"].as_str().map(PathBuf::from)
    }

    pub fn register(&self, base: &Path) -> io::Result<Vec<&'static str>> {
        self.register_unless(base, |_| false)
    }

    pub fn register_unless(
        &self,
        base: &Path,
        mut held: impl FnMut(&Path) -> bool,
    ) -> io::Result<Vec<&'static str>> {
        let manifest = serde_json::to_vec_pretty(&self.manifest())?;
        let (mut registered, mut written) = (Vec::new(), Vec::new());
        for (browser, root) in browser_dirs(base) {
            let path = manifest_path(&root, &self.name);
            if !root.is_dir() || written.contains(&path) {
                continue;
            }
            written.push(path.clone());
            if Self::holder(&path).is_some_and(|other| other != self.path && held(&other)) {
                continue;
            }
            if let Some(hosts) = path.parent() {
                fs::create_dir_all(hosts)?;
            }
            fs::write(&path, &manifest)?;
            registered.push(browser);
        }
        Ok(registered)
    }

    pub fn unregister(&self, base: &Path) -> Vec<&'static str> {
        browser_dirs(base)
            .into_iter()
            .filter_map(|(browser, root)| {
                let path = manifest_path(&root, &self.name);
                (self.owns(&path) && fs::remove_file(path).is_ok()).then_some(browser)
            })
            .collect()
    }
}
