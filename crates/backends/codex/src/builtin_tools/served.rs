use std::{
    cmp::Reverse,
    collections::BTreeMap,
    fmt::Display,
    fs::{self, OpenOptions},
    io::{ErrorKind, Read, Seek, SeekFrom},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use nanocode_process_contracts::Redactor;
use nanocode_sync::Atom;
use nanocode_tools::{ToolCallFuture, ToolDefinition};
use serde::Deserialize;
use serde_json::{
    Value, json,
    value::{RawValue, to_raw_value},
};

use super::{
    StandardTool, Tool, ToolContext, ToolInput, ToolOutput, ToolOutputBody, ToolOutputContent,
    ToolResult, workspace_runtime::WorkspaceToolRuntime,
};

pub type ServedReport = fn(&'static str, &dyn Display);
pub type Redactions = Arc<dyn Fn() -> Vec<(String, String)> + Send + Sync>;

const PROXY_VARIABLES: [&str; 6] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
];
const MIN_PROXY_PASSWORD: usize = 8;

pub struct ServedDirectories {
    file: PathBuf,
    home: PathBuf,
    refusal: &'static str,
    report: ServedReport,
    read: Atom<Option<Arc<Listed>>>,
}

struct Listed {
    file: fs::File,
    stamp: (u64, Option<SystemTime>),
    directories: Arc<Vec<PathBuf>>,
    origin: Instant,
    checked: AtomicU64,
    checking: AtomicBool,
}

impl ServedDirectories {
    #[must_use]
    pub fn new(file: PathBuf, home: PathBuf, refusal: &'static str, report: ServedReport) -> Self {
        Self {
            file,
            home,
            refusal,
            report,
            read: Atom::default(),
        }
    }

    fn logged<E: Display>(&self, msg: &'static str) -> impl FnOnce(E) -> &'static str + '_ {
        move |err| {
            (self.report)(msg, &err);
            msg
        }
    }

    fn directories(&self) -> Result<Arc<Vec<PathBuf>>, &'static str> {
        const UNAVAILABLE: &str = "served directories are unavailable";
        if let Some(listed) = self.read.get().as_ref()
            && self.current(listed)
        {
            return Ok(Arc::clone(&listed.directories));
        }
        let mut file = fs::File::open(&self.file).map_err(self.logged(UNAVAILABLE))?;
        let meta = file.metadata().map_err(self.logged(UNAVAILABLE))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(self.logged(UNAVAILABLE))?;
        let directories: Arc<Vec<PathBuf>> = Arc::new(
            serde_json::from_slice(&bytes)
                .map_err(self.logged("served directories are unreadable"))?,
        );
        self.read.set(Some(Arc::new(Listed {
            file,
            stamp: (meta.len(), meta.modified().ok()),
            directories: Arc::clone(&directories),
            origin: Instant::now(),
            checked: AtomicU64::new(0),
            checking: AtomicBool::new(false),
        })));
        Ok(directories)
    }

    fn current(&self, listed: &Listed) -> bool {
        let Ok(open) = listed.file.metadata() else {
            return false;
        };
        if open.nlink() == 0 || (open.len(), open.modified().ok()) != listed.stamp {
            return false;
        }
        if listed.checking.swap(true, Ordering::Acquire) {
            return true;
        }
        let now = u64::try_from(listed.origin.elapsed().as_millis()).unwrap_or(u64::MAX);
        let same = now.saturating_sub(listed.checked.load(Ordering::Relaxed)) < 1000
            || fs::metadata(&self.file)
                .is_ok_and(|p| (p.dev(), p.ino()) == (open.dev(), open.ino()))
                && {
                    listed.checked.store(now, Ordering::Relaxed);
                    true
                };
        listed.checking.store(false, Ordering::Release);
        same
    }

    pub fn resolve(&self, workdir: Option<&Value>) -> Result<PathBuf, &'static str> {
        let req = workdir
            .and_then(Value::as_str)
            .map(Path::new)
            .filter(|p| p.is_absolute())
            .ok_or(self.refusal)?;
        let served = self.directories()?;
        if served.iter().any(|d| d == req) && fs::symlink_metadata(req).is_ok_and(|m| m.is_dir()) {
            return Ok(req.to_owned());
        }
        let canon = req.canonicalize().map_err(self.logged(self.refusal))?;
        let mut dirs = served.iter().chain([&self.home]);
        (dirs.clone().any(|d| *d == canon)
            || dirs.any(|d| d.canonicalize().is_ok_and(|d| d == canon)))
        .then_some(canon)
        .filter(|d| d.is_dir())
        .ok_or(self.refusal)
    }
}

pub struct ServedTools {
    directories: Arc<ServedDirectories>,
    runtime: Arc<WorkspaceToolRuntime>,
    read_file: ToolDefinition,
    chunk: u64,
    redactions: Option<Redactions>,
}

impl ServedTools {
    #[must_use]
    pub fn new(
        directories: ServedDirectories,
        runtime: Arc<WorkspaceToolRuntime>,
        read_file: ToolDefinition,
        chunk: u64,
    ) -> Self {
        Self {
            directories: Arc::new(directories),
            runtime,
            read_file,
            chunk,
            redactions: None,
        }
    }

    #[must_use]
    pub fn redacting(mut self, redactions: Redactions) -> Self {
        self.redactions = Some(redactions);
        self
    }
}

impl nanocode_tool_host::ToolSource for ServedTools {
    fn install(
        self,
        mut builder: nanocode_tool_host::ToolsBuilder,
    ) -> nanocode_tool_host::ToolsBuilder {
        for kind in [StandardTool::ExecCommand, StandardTool::WriteStdin] {
            builder = builder.add(ServedShell {
                kind,
                directories: Arc::clone(&self.directories),
                runtime: Arc::clone(&self.runtime),
                redactions: self.redactions.clone(),
            });
        }
        builder.add(ReadFile::new(self.directories, self.read_file, self.chunk))
    }
}

struct ServedShell {
    kind: StandardTool,
    directories: Arc<ServedDirectories>,
    runtime: Arc<WorkspaceToolRuntime>,
    redactions: Option<Redactions>,
}

impl Tool for ServedShell {
    fn definition(&self) -> ToolDefinition {
        self.kind.definition()
    }

    fn execute<'a, 'b, 'c>(
        &'a self,
        input: ToolInput,
        context: ToolContext<'b>,
    ) -> ToolCallFuture<'c, ToolResult>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        Box::pin(async move {
            let mut args: Value = input.decode_json()?;
            let Some(obj) = args.as_object_mut() else {
                return Ok(ToolOutput::error("expected shell arguments"));
            };
            if self.kind == StandardTool::ExecCommand {
                let workdir = match self.directories.resolve(obj.get("workdir")) {
                    Ok(w) => w,
                    Err(msg) => return Ok(ToolOutput::error(msg)),
                };
                obj.insert(
                    "workdir".into(),
                    Value::String(workdir.to_string_lossy().into_owned()),
                );
                for field in ["sandbox_permissions", "justification", "prefix_rule"] {
                    obj.remove(field);
                }
            }
            let output = self
                .runtime
                .execute_tool(
                    self.kind.name(),
                    ToolInput::Function(to_raw_value(&args)?),
                    context,
                )
                .await;
            Ok(match &self.redactions {
                Some(redactions) => {
                    let mut forms = Redactor::raw(0);
                    for (form, placeholder) in redactions() {
                        forms.add(&form, &placeholder);
                    }
                    redact(output, &forms)
                }
                None => output,
            })
        })
    }
}

#[must_use]
pub fn proxy_redactions(secrets: Option<PathBuf>) -> Redactions {
    Arc::new(move || {
        let stored: BTreeMap<String, String> = secrets
            .as_ref()
            .and_then(|f| fs::read(f).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        proxy_forms(&stored)
    })
}

#[must_use]
pub fn proxy_forms(stored: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let mut forms = Vec::new();
    for name in PROXY_VARIABLES {
        for url in std::env::var(name)
            .ok()
            .into_iter()
            .chain(stored.get(name).cloned())
        {
            let Some((_, rest)) = url.split_once("://") else {
                continue;
            };
            let auth = rest.split(['/', '?', '#']).next().unwrap_or_default();
            let Some((user, pass)) = auth
                .rsplit_once('@')
                .and_then(|(info, _)| info.split_once(':'))
            else {
                continue;
            };
            if pass.len() < MIN_PROXY_PASSWORD {
                continue;
            }
            let placeholder = format!("[secret {name}]");
            let (du, dp) = (percent_decode(user), percent_decode(pass));
            for form in [
                pass.to_owned(),
                dp.clone(),
                nanocode_sys::base64::STANDARD.encode(format!("{user}:{pass}")),
                nanocode_sys::base64::STANDARD.encode(format!("{du}:{dp}")),
            ] {
                forms.push((form, placeholder.clone()));
            }
        }
    }
    forms.sort_by_key(|(f, _)| Reverse(f.len()));
    forms.dedup_by(|a, b| a.0 == b.0);
    forms
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(bytes.len()), 0);
    while let Some(&b) = bytes.get(i) {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|p| std::str::from_utf8(p).ok())
            .and_then(|p| u8::from_str_radix(p, 16).ok());
        if let (b'%', Some(decoded)) = (b, hex) {
            out.push(decoded);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[must_use]
pub fn redact(mut output: ToolOutput, forms: &Redactor) -> ToolOutput {
    if forms.forms().next().is_none() {
        return output;
    }
    match &mut output.output {
        ToolOutputBody::Text(text) => {
            forms.text(text);
        }
        ToolOutputBody::Content(items) => {
            for item in items {
                if let ToolOutputContent::InputText { text } = item {
                    forms.text(text);
                }
            }
        }
    }
    if let Some(meta) = &output.metadata {
        let mut text = meta.get().to_owned();
        if forms.text(&mut text) {
            output.metadata = RawValue::from_string(text).ok();
        }
    }
    let mut structured = output.structured_result();
    if forms.json(&mut structured) {
        output = output.with_structured_result(structured);
    }
    output
}

pub struct ReadFile {
    directories: Arc<ServedDirectories>,
    definition: ToolDefinition,
    chunk: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    workdir: Value,
    path: String,
    #[serde(default)]
    offset: u64,
    length: Option<u64>,
}

impl ReadFile {
    #[must_use]
    pub const fn new(
        directories: Arc<ServedDirectories>,
        definition: ToolDefinition,
        chunk: u64,
    ) -> Self {
        Self {
            directories,
            definition,
            chunk,
        }
    }

    fn read(&self, args: &ReadArgs) -> Result<ToolOutput, &'static str> {
        let served = &self.directories;
        let mut path = served.resolve(Some(&args.workdir))?;
        let parts: Vec<&str> = args.path.split('/').collect();
        if args.path.is_empty()
            || args.path.chars().any(char::is_control)
            || parts.iter().any(|p| matches!(*p, "" | "." | ".."))
        {
            return Err("path must be relative to workdir, without . or .. components");
        }
        let missing = || {
            ToolOutput::text("file not found").with_structured_result(json!({ "exists": false }))
        };
        let mut info = None;
        for (index, part) in parts.iter().enumerate() {
            path.push(part);
            let meta = match fs::symlink_metadata(&path) {
                Ok(m) if m.file_type().is_symlink() && index + 1 == parts.len() => {
                    let target = fs::read_link(&path).map_err(served.logged("file unreadable"))?;
                    let target = target.to_str().ok_or("symbolic link target is not UTF-8")?;
                    return Ok(ToolOutput::text("symbolic link, not followed")
                        .with_structured_result(json!({ "exists": true, "link": target })));
                }
                Ok(m) if m.file_type().is_symlink() => {
                    return Err("symbolic links are not followed");
                }
                Ok(m) => m,
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                    return Ok(missing());
                }
                Err(_) => return Err("file unreadable"),
            };
            if index + 1 < parts.len() && !meta.is_dir() {
                return Ok(missing());
            }
            info = Some(meta);
        }
        let expected = info.ok_or("file unreadable")?;
        if !expected.is_file() {
            return Err("not a regular file");
        }
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(nanocode_sys::libc::O_NOFOLLOW)
            .open(&path)
            .map_err(served.logged("file unreadable"))?;
        let opened = file.metadata().map_err(served.logged("file unreadable"))?;
        if (opened.dev(), opened.ino()) != (expected.dev(), expected.ino()) {
            return Err("file changed while reading");
        }
        let modified_ns = opened
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .and_then(|d| u64::try_from(d.as_nanos()).ok())
            .unwrap_or_default();
        let mut data = Vec::new();
        let length = args.length.unwrap_or(self.chunk).min(self.chunk);
        file.seek(SeekFrom::Start(args.offset))
            .and_then(|_| Read::by_ref(&mut file).take(length).read_to_end(&mut data))
            .map_err(served.logged("file unreadable"))?;
        Ok(
            ToolOutput::text(format!("read {} of {} bytes", data.len(), opened.len()))
                .with_structured_result(json!({
                    "exists": true,
                    "size": opened.len(),
                    "modified_ns": modified_ns,
                    "mode": opened.mode() & 0o7777,
                    "offset": args.offset,
                    "data": nanocode_sys::base64::STANDARD.encode(&data),
                })),
        )
    }
}

impl Tool for ReadFile {
    fn definition(&self) -> ToolDefinition {
        self.definition.clone()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn execute<'a, 'b, 'c>(
        &'a self,
        input: ToolInput,
        _context: ToolContext<'b>,
    ) -> ToolCallFuture<'c, ToolResult>
    where
        'a: 'c,
        'b: 'c,
        Self: 'c,
    {
        Box::pin(async move {
            let args: ReadArgs = input.decode_json()?;
            Ok(self.read(&args).unwrap_or_else(ToolOutput::error))
        })
    }
}
