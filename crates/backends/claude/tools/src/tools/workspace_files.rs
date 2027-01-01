use crate::tools::{
    SessionEnvironment, ToolContent, ToolOutput, ToolResultBlock, media::MediaReadOptions,
    text_files::Known,
};
use nanocode_sync::Atom;
use serde_json::Value;
use std::{
    collections::HashMap,
    fs,
    hash::Hasher as _,
    io::{BufRead as _, BufReader, ErrorKind, Read as _, Seek as _, SeekFrom, Write as _},
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

#[derive(Clone, Copy, Debug)]
enum View {
    Part,
    Truncated,
    Whole(u64),
    Current(u64),
}

#[derive(Clone, Copy, Debug)]
struct Seen {
    modified: SystemTime,
    view: View,
}

#[derive(Clone, Debug)]
pub struct ClaudeWorkspaceFiles {
    root: PathBuf,
    base: PathBuf,
    confined: bool,
    media: MediaReadOptions,
    read_first: bool,
    read_token_budget: usize,
    reads: Arc<Atom<HashMap<PathBuf, Seen>>>,
}

fn canon(path: &Path, label: &str) -> Result<PathBuf, String> {
    fs::canonicalize(path).map_err(|e| format!("{label}: {e}"))
}

impl ClaudeWorkspaceFiles {
    fn init(root: PathBuf, base: PathBuf, confined: bool) -> Self {
        Self {
            root,
            base,
            confined,
            media: MediaReadOptions::default(),
            read_first: false,
            read_token_budget: usize::MAX,
            reads: Arc::default(),
        }
    }

    fn canonical_dir(dir: &Path, label: &str) -> Result<PathBuf, String> {
        let real = canon(dir, label)?;
        if !real.is_dir() {
            return Err(format!("{label} is not a directory"));
        }
        Ok(real)
    }

    pub fn new(root: impl AsRef<Path>) -> Result<Self, String> {
        let root = Self::canonical_dir(root.as_ref(), "workspace root")?;
        Ok(Self::init(root.clone(), root, false))
    }

    pub fn machine(directory: impl AsRef<Path>) -> Result<Self, String> {
        let base = Self::canonical_dir(directory.as_ref(), "directory")?;
        let root = base
            .ancestors()
            .last()
            .ok_or("directory has no filesystem root")?
            .to_path_buf();
        Ok(Self::init(root, base, false))
    }

    pub fn confined(directory: impl AsRef<Path>) -> Result<Self, String> {
        let base = Self::canonical_dir(directory.as_ref(), "directory")?;
        Ok(Self::init(base.clone(), base, true))
    }

    fn inside(&self, real: PathBuf) -> Result<PathBuf, String> {
        if self.confined && !real.starts_with(&self.root) {
            return Err(format!(
                "{} is outside {}, the only directory these file tools may use",
                real.display(),
                self.root.display()
            ));
        }
        Ok(real)
    }

    fn creatable(&self, parent: &Path) -> Result<(), String> {
        if !self.confined {
            return Ok(());
        }
        let mut existing = parent;
        let real = loop {
            match fs::canonicalize(existing) {
                Ok(real) => break real,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    existing = existing.parent().ok_or("file has no parent")?;
                }
                Err(e) => return Err(format!("parent: {e}")),
            }
        };
        self.inside(real)?;
        let missing = parent
            .strip_prefix(existing)
            .map_err(|e| format!("parent: {e}"))?;
        if missing
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
        {
            Ok(())
        } else {
            Err(format!(
                "{} leaves {} through directories that do not exist yet",
                parent.display(),
                self.root.display()
            ))
        }
    }

    #[must_use]
    pub fn with_media_options(mut self, media: MediaReadOptions) -> Self {
        self.media = media;
        self
    }

    #[must_use]
    pub const fn with_read_token_budget(mut self, tokens: usize) -> Self {
        self.read_token_budget = tokens;
        self
    }

    #[must_use]
    pub fn with_model(mut self, model: &str) -> Self {
        self.read_first = super::text_files::reads_first(model);
        self
    }

    #[must_use]
    pub fn definitions() -> Vec<Value> {
        super::text_files::definitions()
    }

    #[must_use]
    pub fn tool_schemas() -> Vec<Value> {
        Self::definitions()
    }

    pub async fn execute(&self, name: &str, input: Value) -> Result<String, String> {
        let output = self.execute_output(name, input).await?;
        match output.content {
            ToolContent::Text(text) if output.is_error => Err(text),
            ToolContent::Text(text) => Ok(text),
            ToolContent::Blocks(blocks) => blocks.into_iter().try_fold(String::new(), |mut acc, b| match b {
                ToolResultBlock::Text { text } => {
                    acc.push_str(&text);
                    Ok(acc)
                }
                _ => Err("Read returned media; use execute_output to preserve native Claude content blocks".into()),
            }),
        }
    }

    pub async fn execute_output(&self, name: &str, input: Value) -> Result<ToolOutput, String> {
        self.execute_output_in_session(name, input, None).await
    }

    pub async fn execute_output_in_session(
        &self,
        name: &str,
        input: Value,
        session: Option<SessionEnvironment>,
    ) -> Result<ToolOutput, String> {
        let (this, name) = (self.clone(), name.to_owned());
        nanocode_platform::spawn_blocking(move || {
            if name == "Read" {
                if !input.is_object() {
                    return Err("Read input must be an object".into());
                }
                super::text_files::check("Read", &input)?;
                if input.get("allow_large").is_some_and(|v| !v.is_boolean()) {
                    return Err("allow_large must be a boolean".into());
                }
                let file_path = Self::field(&input, "file_path")?;
                if let Some(err) = super::text_files::binary(file_path) {
                    return Err(err);
                }
                if let Some(err) = this.unreadable(file_path)? {
                    return Ok(ToolOutput::error(err));
                }
                let (_, path) = this.file(file_path)?;
                if let Some(output) =
                    crate::tools::media::read(&path, &input, &this.media, session.as_ref())?
                {
                    return Ok(output);
                }
                return Ok(match this.read(&input) {
                    Ok(text) => ToolOutput::text(text),
                    Err(err) => ToolOutput::error(err),
                });
            }
            super::text_files::check(&name, &input)?;
            match name.as_str() {
                "Write" => this.write(&input),
                "Edit" => this.edit(&input),
                _ => Err(format!("unknown workspace tool: {name}")),
            }
        })
        .await
        .map_err(|e| format!("workspace task: {e}"))?
    }

    fn field<'a>(input: &'a Value, key: &str) -> Result<&'a str, String> {
        input
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| format!("missing or invalid {key}"))
    }

    fn resolve(&self, text: &str) -> Result<PathBuf, String> {
        if text.is_empty() {
            return Err("file path is empty".into());
        }
        Ok(self.base.join(text))
    }

    fn relative_path(&self, path: &Path) -> PathBuf {
        path.strip_prefix(&self.root).unwrap_or(path).to_path_buf()
    }

    fn file(&self, text: &str) -> Result<(PathBuf, PathBuf), String> {
        let real = self.inside(canon(&self.resolve(text)?, "path")?)?;
        if !real.is_file() {
            return Err("path is not a regular file".into());
        }
        Ok((self.relative_path(&real), real))
    }

    fn unreadable(&self, text: &str) -> Result<Option<String>, String> {
        let path = self.resolve(text)?;
        match fs::canonicalize(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Some(self.missing(&path))),
            Ok(real) => Ok(self.inside(real)?.is_dir().then(|| {
                format!(
                    "EISDIR: illegal operation on a directory, read '{}'",
                    path.display()
                )
            })),
            Err(_) => Ok(None),
        }
    }

    fn missing(&self, path: &Path) -> String {
        let mut text = format!(
            "File does not exist. Note: your current working directory is {}.",
            self.base.display()
        );
        if let Some(sim) = self.beside(path).or_else(|| similar(path)) {
            text.push_str(&format!(" Did you mean {sim}?"));
        }
        text
    }

    fn beside(&self, path: &Path) -> Option<String> {
        let parent = self.base.parent()?;
        let path = path
            .parent()
            .and_then(|d| fs::canonicalize(d).ok())
            .and_then(|d| Some(d.join(path.file_name()?)))
            .unwrap_or_else(|| path.to_path_buf());
        let rest = path.strip_prefix(parent).ok()?;
        if rest.as_os_str().is_empty() || path.starts_with(&self.base) {
            return None;
        }
        let candidate = self.base.join(rest);
        candidate.exists().then(|| candidate.display().to_string())
    }

    fn seen(&self, path: &Path, view: View) {
        if let Some(modified) = modified(path) {
            self.reads.update(|r| {
                r.insert(path.to_path_buf(), Seen { modified, view });
            });
        }
    }

    fn read_text(path: &Path) -> Result<String, String> {
        fs::read_to_string(path).map_err(|e| format!("read: {e}"))
    }

    fn read(&self, input: &Value) -> Result<String, String> {
        if input.get("pages").is_some() {
            return Err("pages is only applicable to PDF files".into());
        }
        let file_path = Self::field(input, "file_path")?;
        let (_, path) = self.file(file_path)?;
        let metadata = fs::metadata(&path).map_err(|e| format!("read: {e}"))?;
        let size = metadata.len();
        let (text, whole) =
            super::text_files::read_view(file_path, size, input, self.read_token_budget, || {
                let mut file = fs::File::open(&path).map_err(|e| format!("read: {e}"))?;
                let mut last = [0u8];
                let trailing = size > 0
                    && file.seek(SeekFrom::End(-1)).is_ok()
                    && file.read_exact(&mut last).is_ok()
                    && last[0] == b'\n';
                file.seek(SeekFrom::Start(0))
                    .map_err(|e| format!("read: {e}"))?;
                Ok(BufReader::new(file)
                    .lines()
                    .map(|l| l.map_err(|e| format!("read: {e}")))
                    .chain(trailing.then(|| Ok(String::new()))))
            })?;
        let paged = input
            .get("limit")
            .and_then(Value::as_u64)
            .is_some_and(|l| l > 0)
            || input
                .get("offset")
                .and_then(Value::as_i64)
                .is_some_and(|o| o > 1);
        if let Ok(modified) = metadata.modified() {
            let view = match (whole, paged) {
                (true, _) => {
                    View::Current(digest(&fs::read(&path).map_err(|e| format!("read: {e}"))?))
                }
                (false, true) => View::Part,
                (false, false) => View::Truncated,
            };
            self.reads.update(|r| {
                r.insert(path.clone(), Seen { modified, view });
            });
        }
        Ok(text)
    }

    fn write_target(&self, text: &str) -> Result<(PathBuf, PathBuf), String> {
        let mut path = self.resolve(text)?;
        loop {
            match fs::canonicalize(&path) {
                Ok(real) => {
                    let real = self.inside(real)?;
                    if real.is_dir() {
                        return Err(format!(
                            "{text} is a directory, not a file. To create a file inside it, include the file name in file_path."
                        ));
                    }
                    if !real.is_file() {
                        return Err(format!(
                            "{text} exists but is not a regular file (a device, FIFO or socket). Write only creates or overwrites regular files."
                        ));
                    }
                    return Ok((self.relative_path(&real), real));
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    match fs::symlink_metadata(&path) {
                        Ok(m) if m.file_type().is_symlink() => {
                            let target =
                                fs::read_link(&path).map_err(|e| format!("read link: {e}"))?;
                            path = path.parent().ok_or("file has no parent")?.join(target);
                            continue;
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == ErrorKind::NotFound => {}
                        Err(e) => return Err(format!("check target: {e}")),
                    }
                    let parent = path.parent().ok_or("file has no parent")?;
                    self.creatable(parent)?;
                    fs::create_dir_all(parent).map_err(|e| format!("create directory: {e}"))?;
                    let parent = self.inside(canon(parent, "parent")?)?;
                    let path = parent.join(path.file_name().ok_or("file has no name")?);
                    return Ok((self.relative_path(&path), path));
                }
                Err(e) => return Err(format!("path: {e}")),
            }
        }
    }

    fn link(&self, text: &str) -> Result<Option<String>, String> {
        let path = lexical(&self.resolve(text)?);
        if !fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Ok(None);
        }
        Ok(landing(&path).map(|l| {
            format!("Refusing to write {}: it is a symbolic link. Write to the link's target path instead: {}.", path.display(), l.display())
        }))
    }

    fn write(&self, input: &Value) -> Result<ToolOutput, String> {
        let (content, file_path) = (
            Self::field(input, "content")?,
            Self::field(input, "file_path")?,
        );
        let link = self.link(file_path)?;
        if let Some(refusal) = &link
            && !self.resolve(file_path)?.exists()
        {
            return Ok(ToolOutput::error(refusal.clone()));
        }
        let (_, path) = self.write_target(file_path)?;
        let existed = path.exists();
        let seen = self.reads.read(|r| r.get(&path).copied());
        if existed && self.read_first && seen.is_none_or(|s| matches!(s.view, View::Truncated)) {
            return Err(super::text_files::NOT_READ.into());
        }
        if existed
            && let Some(seen) = seen
            && modified(&path).is_some_and(|m| m > seen.modified)
        {
            let cur = digest(&fs::read(&path).map_err(|e| format!("read: {e}"))?);
            if !matches!(seen.view, View::Whole(k) | View::Current(k) if k == cur) {
                return Err(super::text_files::MODIFIED_SINCE_READ.into());
            }
        }
        if let Some(refusal) = link {
            return Ok(ToolOutput::error(refusal));
        }
        atomic_write(&path, content)?;
        self.seen(&path, View::Current(digest(content.as_bytes())));
        Ok(ToolOutput::text(super::text_files::written(
            file_path, existed,
        )))
    }

    fn edit(&self, input: &Value) -> Result<ToolOutput, String> {
        let text = Self::field(input, "file_path")?;
        let edit = super::text_files::Edit::parse(input)?;
        let target = self.resolve(text)?;
        match fs::canonicalize(&target) {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if !edit.creates() {
                    return Err(self.missing(&target));
                }
                let (updated, _) = edit.apply("")?;
                if let Some(refusal) = self.link(text)? {
                    return Ok(ToolOutput::error(refusal));
                }
                let (_, path) = self.write_target(text)?;
                atomic_write(&path, &updated)?;
                self.seen(&path, View::Current(digest(updated.as_bytes())));
                return Ok(ToolOutput::text(super::text_files::edited(
                    text,
                    edit.replace_all(),
                )));
            }
            Ok(real) => {
                if self.inside(real)?.is_dir() {
                    return Err(
                        "Error calling tool (Edit): EISDIR: illegal operation on a directory, read"
                            .into(),
                    );
                }
            }
            _ => {}
        }
        let (_, existing) = self.file(text)?;
        let content = Self::read_text(&existing)?;
        let current = digest(content.as_bytes());
        let seen = self.reads.read(|r| r.get(&existing).copied());
        if self.read_first
            && edit.changes()
            && !edit.creates()
            && seen.is_none_or(|s| matches!(s.view, View::Truncated))
        {
            return Err(super::text_files::NOT_READ.into());
        }
        let stale = seen.is_some_and(|s| {
            modified(&existing).is_some_and(|m| m > s.modified)
                && !matches!(s.view, View::Whole(k) | View::Current(k) if k == current)
        });
        let (updated, _) = match edit.apply(&content) {
            Err(_) if self.read_first && stale && edit.changes() && !edit.creates() => {
                return Err(super::text_files::MODIFIED_SINCE_READ.into());
            }
            applied => applied?,
        };
        let known = match seen.map(|s| s.view) {
            _ if stale => Known::Stale,
            Some(View::Current(k)) if k == current => Known::Current,
            _ => Known::Unread,
        };
        if let Some(refusal) = self.link(text)? {
            return Ok(ToolOutput::error(refusal));
        }
        let (_, path) = self.write_target(text)?;
        if Self::read_text(&path)? != content {
            return Err("file changed during edit".into());
        }
        atomic_write(&path, &updated)?;
        let updated = digest(updated.as_bytes());
        self.seen(
            &path,
            match known {
                _ if matches!(seen.map(|s| s.view), Some(View::Truncated)) => View::Truncated,
                Known::Current => View::Current(updated),
                Known::Unread | Known::Stale => View::Whole(updated),
            },
        );
        Ok(ToolOutput::text(super::text_files::edited_with(
            text,
            edit.replace_all(),
            known,
        )))
    }
}

fn digest(bytes: &[u8]) -> u64 {
    let mut h = std::hash::DefaultHasher::new();
    h.write(bytes);
    h.finish()
}

fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

fn landing(link: &Path) -> Option<PathBuf> {
    let mut path = link.to_path_buf();
    loop {
        match fs::canonicalize(&path) {
            Ok(real) => return Some(real),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        match fs::read_link(&path) {
            Ok(target) => path = fs::canonicalize(path.parent()?).ok()?.join(target),
            Err(_) => return Some(lexical(&path)),
        }
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

fn similar(path: &Path) -> Option<String> {
    let (name, stem) = (path.file_name()?, path.file_stem()?);
    fs::read_dir(path.parent()?)
        .ok()?
        .flatten()
        .map(|e| e.file_name())
        .find(|entry| {
            let p = Path::new(entry);
            p.as_os_str() != name
                && p.file_stem() == Some(stem)
                && p.extension().is_none_or(|ext| {
                    ext.to_str().is_some_and(|s| {
                        (1..=32).contains(&s.chars().count())
                            && s.chars()
                                .all(|c| c.is_alphanumeric() || "_+~#-".contains(c))
                    })
                })
        })?
        .into_string()
        .ok()
}

fn atomic_write(path: &Path, content: &str) -> Result<(), String> {
    let parent = path.parent().ok_or("file has no parent")?;
    let existing = fs::metadata(path).ok();
    #[cfg(unix)]
    let permissions = existing.is_none().then(|| {
        use std::os::unix::fs::PermissionsExt;
        fs::Permissions::from_mode(0o666)
    });
    #[cfg(not(unix))]
    let permissions: Option<fs::Permissions> = None;
    let mut file =
        nanocode_platform::TemporaryFile::with_permissions_in(parent, permissions.as_ref())
            .map_err(|e| format!("create temp file: {e}"))?;
    file.write_all(content.as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    flush_to_disk(file.as_file()).map_err(|e| format!("sync: {e}"))?;
    if let Some(meta) = existing {
        file.as_file()
            .set_permissions(meta.permissions())
            .map_err(|e| format!("permissions: {e}"))?;
    }
    file.persist(path).map_err(|e| format!("rename: {e}"))?;
    Ok(())
}

#[cfg(unix)]
fn flush_to_disk(file: &fs::File) -> std::io::Result<()> {
    nanocode_platform::unix::sync_file(file)
}

#[cfg(not(unix))]
fn flush_to_disk(file: &fs::File) -> std::io::Result<()> {
    file.sync_all()
}
