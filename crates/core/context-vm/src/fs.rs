use crate::{ContextMemory, PageId};
use nanocode_bytes::Bytes;
use nanocode_shell::{
    FileDownload, FileSystem, FileUpload, Kind, Links, Remove, Reply, SHA256_BYTES, Stat,
    WholeFile, Write, Wrote, normalize,
};
use std::{io, rc::Rc};

const ROOT_PATH: &[u8] = b"/";
const CONTEXT_DIR: &[u8] = b"/context";
const CONTEXT_PREFIX: &[u8] = b"/context/";
const OBJECTS_DIR: &[u8] = b"/context/objects";
const OBJECTS_PREFIX: &[u8] = b"/context/objects/";
const OUTPUTS_DIR: &[u8] = b"/context/outputs";
const OUTPUTS_PREFIX: &[u8] = b"/context/outputs/";
const STATUS_PATH: &[u8] = b"/context/status";
const PINS_PATH: &[u8] = b"/context/pins";
const CURRENT_JSON_PATH: &[u8] = b"/context/current.json";
const CTL_PATH: &[u8] = b"/context/ctl";

pub(crate) const CMD_COMPACT: &[u8] = b"/context/compact";
pub(crate) const CMD_RESTORE: &[u8] = b"/context/restore";
pub(crate) const CMD_PIN: &[u8] = b"/context/pin";
pub(crate) const CMD_UNPIN: &[u8] = b"/context/unpin";

const DIR_MODE: u32 = 0o555;
const FILE_MODE: u32 = 0o444;
const CTL_MODE: u32 = 0o222;
const EXEC_MODE: u32 = 0o555;

const CONTEXT_ENTRIES: [(&[u8], Kind); 10] = [
    (b"compact", Kind::File),
    (b"ctl", Kind::File),
    (b"current.json", Kind::File),
    (b"objects", Kind::Dir),
    (b"outputs", Kind::Dir),
    (b"pin", Kind::File),
    (b"pins", Kind::File),
    (b"restore", Kind::File),
    (b"status", Kind::File),
    (b"unpin", Kind::File),
];

struct SharedFs(Rc<dyn FileSystem>);

impl FileSystem for SharedFs {
    fn stat(&self, path: &[u8], follow: bool) -> Reply<Stat> {
        self.0.stat(path, follow)
    }
    fn read(&self, path: &[u8], limit: u64) -> Reply<Bytes> {
        self.0.read(path, limit)
    }
    fn write(&self, path: &[u8], data: &[u8], how: Write) -> Reply<()> {
        self.0.write(path, data, how)
    }
    fn list(&self, path: &[u8]) -> Reply<Vec<Vec<u8>>> {
        self.0.list(path)
    }
    fn list_kinds(&self, path: &[u8]) -> Reply<Vec<(Vec<u8>, Option<Kind>)>> {
        self.0.list_kinds(path)
    }
    fn mkdir(&self, path: &[u8], mode: u32) -> Reply<()> {
        self.0.mkdir(path, mode)
    }
    fn remove(&self, path: &[u8], what: Remove) -> Reply<()> {
        self.0.remove(path, what)
    }
    fn rename(&self, from: &[u8], to: &[u8]) -> Reply<()> {
        self.0.rename(from, to)
    }
    fn symlink(&self, target: &[u8], link: &[u8]) -> Reply<()> {
        self.0.symlink(target, link)
    }
    fn read_link(&self, path: &[u8]) -> Reply<Vec<u8>> {
        self.0.read_link(path)
    }
    fn hard_link(&self, existing: &[u8], link: &[u8]) -> Reply<()> {
        self.0.hard_link(existing, link)
    }
    fn links(&self, path: &[u8], follow: bool) -> Option<Links> {
        self.0.links(path, follow)
    }
    fn set_mode(&self, path: &[u8], mode: u32) -> Reply<()> {
        self.0.set_mode(path, mode)
    }
    fn set_mtime(&self, path: &[u8], mtime_ns: i64) -> Reply<()> {
        self.0.set_mtime(path, mtime_ns)
    }
    fn upload(&self, path: &[u8], sha256: [u8; SHA256_BYTES]) -> Reply<Box<dyn FileUpload>> {
        self.0.upload(path, sha256)
    }
    fn download(&self, path: &[u8], limit: u64) -> Reply<FileDownload> {
        self.0.download(path, limit)
    }
    fn write_files(&self, files: &[WholeFile<'_>], dir_mode: u32) -> Reply<Wrote> {
        self.0.write_files(files, dir_mode)
    }
    fn answers_now(&self) -> bool {
        self.0.answers_now()
    }
}

pub fn mount_fs(inner: Rc<dyn FileSystem>, memory: ContextMemory) -> Rc<dyn FileSystem> {
    Rc::new(ContextFs::new(SharedFs(inner), memory))
}

pub struct ContextFs<F> {
    inner: F,
    memory: ContextMemory,
}

impl<F> ContextFs<F> {
    pub const fn new(inner: F, memory: ContextMemory) -> Self {
        Self { inner, memory }
    }

    pub const fn memory(&self) -> &ContextMemory {
        &self.memory
    }

    pub const fn inner(&self) -> &F {
        &self.inner
    }
}

fn is_context_path(path: &[u8]) -> bool {
    path == CONTEXT_DIR || path.starts_with(CONTEXT_PREFIX)
}

const fn is_command_path(path: &[u8]) -> bool {
    matches!(path, CMD_COMPACT | CMD_RESTORE | CMD_PIN | CMD_UNPIN)
}

const fn dir_stat() -> Stat {
    Stat {
        kind: Kind::Dir,
        size: 0,
        mode: DIR_MODE,
        mtime_ns: 0,
    }
}

fn file_stat(size: usize, mode: u32) -> Stat {
    Stat {
        kind: Kind::File,
        size: u64::try_from(size).unwrap_or(u64::MAX),
        mode,
        mtime_ns: 0,
    }
}

fn read_only_error() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "/context is read-only")
}

fn read_virtual(memory: &ContextMemory, path: &[u8]) -> io::Result<Bytes> {
    if path == STATUS_PATH {
        return Ok(Bytes::from(memory.render_status().into_bytes()));
    }
    if path == PINS_PATH {
        return Ok(Bytes::from(memory.render_pins().into_bytes()));
    }
    if path == CURRENT_JSON_PATH {
        return Ok(memory.render_current_json());
    }
    if path == CTL_PATH {
        return Ok(Bytes::new());
    }
    if is_command_path(path) {
        return Ok(Bytes::from_static(b"#!/context/builtin\n"));
    }
    if let Some(raw_id) = path.strip_prefix(OBJECTS_PREFIX) {
        let id_str = std::str::from_utf8(raw_id).map_err(|_| io::ErrorKind::NotFound)?;
        let id = PageId::parse(id_str).map_err(|_| io::ErrorKind::NotFound)?;
        return memory
            .object_json(&id)
            .ok_or_else(|| io::ErrorKind::NotFound.into());
    }
    if let Some(raw_name) = path.strip_prefix(OUTPUTS_PREFIX) {
        let name = std::str::from_utf8(raw_name).map_err(|_| io::ErrorKind::NotFound)?;
        return memory
            .output(name)
            .ok_or_else(|| io::ErrorKind::NotFound.into());
    }
    Err(io::ErrorKind::NotFound.into())
}

fn stat_virtual(memory: &ContextMemory, path: &[u8]) -> io::Result<Stat> {
    if path == CONTEXT_DIR || path == OBJECTS_DIR || path == OUTPUTS_DIR {
        return Ok(dir_stat());
    }
    if path == CTL_PATH {
        return Ok(file_stat(0, CTL_MODE));
    }
    if is_command_path(path) {
        return Ok(file_stat(18, EXEC_MODE));
    }
    let data = read_virtual(memory, path)?;
    Ok(file_stat(data.len(), FILE_MODE))
}

fn list_virtual_kinds(
    memory: &ContextMemory,
    path: &[u8],
) -> io::Result<Vec<(Vec<u8>, Option<Kind>)>> {
    if path == CONTEXT_DIR {
        return Ok(CONTEXT_ENTRIES
            .iter()
            .map(|(name, kind)| (name.to_vec(), Some(*kind)))
            .collect());
    }
    if path == OBJECTS_DIR {
        return Ok(memory
            .object_ids()
            .into_iter()
            .map(|id| (id.as_str().as_bytes().to_vec(), Some(Kind::File)))
            .collect());
    }
    if path == OUTPUTS_DIR {
        return Ok(memory
            .output_names()
            .into_iter()
            .map(|name| (name.into_bytes(), Some(Kind::File)))
            .collect());
    }
    Err(io::ErrorKind::NotFound.into())
}

impl<F: FileSystem> FileSystem for ContextFs<F> {
    fn stat(&self, path: &[u8], follow: bool) -> Reply<Stat> {
        let normalized = normalize(path);
        if is_context_path(&normalized) {
            return Reply::Now(stat_virtual(&self.memory, &normalized));
        }
        self.inner.stat(&normalized, follow)
    }

    fn read(&self, path: &[u8], limit: u64) -> Reply<Bytes> {
        let normalized = normalize(path);
        if is_context_path(&normalized) {
            return Reply::Now(read_virtual(&self.memory, &normalized).and_then(|bytes| {
                if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit {
                    Err(io::ErrorKind::FileTooLarge.into())
                } else {
                    Ok(bytes)
                }
            }));
        }
        self.inner.read(&normalized, limit)
    }

    fn write(&self, path: &[u8], data: &[u8], how: Write) -> Reply<()> {
        let normalized = normalize(path);
        if normalized == CTL_PATH {
            if data.is_empty() {
                return Reply::Now(Ok(()));
            }
            let Ok(text) = std::str::from_utf8(data) else {
                return Reply::Now(Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "control command must be UTF-8",
                )));
            };
            if text.trim().is_empty() {
                return Reply::Now(Ok(()));
            }
            return Reply::Now(
                self.memory
                    .apply_ctl(text)
                    .map(|_| ())
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error)),
            );
        }
        if is_context_path(&normalized) {
            return Reply::Now(Err(read_only_error()));
        }
        self.inner.write(&normalized, data, how)
    }

    fn list(&self, path: &[u8]) -> Reply<Vec<Vec<u8>>> {
        let normalized = normalize(path);
        if is_context_path(&normalized) {
            return Reply::Now(
                list_virtual_kinds(&self.memory, &normalized)
                    .map(|entries| entries.into_iter().map(|(name, _)| name).collect()),
            );
        }
        if normalized == ROOT_PATH {
            return self.inner.list(&normalized).map(|result| {
                let mut names = result?;
                if !names.iter().any(|name| name == b"context") {
                    names.push(b"context".to_vec());
                    names.sort();
                }
                Ok(names)
            });
        }
        self.inner.list(&normalized)
    }

    fn list_kinds(&self, path: &[u8]) -> Reply<Vec<(Vec<u8>, Option<Kind>)>> {
        let normalized = normalize(path);
        if is_context_path(&normalized) {
            return Reply::Now(list_virtual_kinds(&self.memory, &normalized));
        }
        if normalized == ROOT_PATH {
            return self.inner.list_kinds(&normalized).map(|result| {
                let mut entries = result?;
                if !entries.iter().any(|(name, _)| name == b"context") {
                    entries.push((b"context".to_vec(), Some(Kind::Dir)));
                    entries.sort_by(|left, right| left.0.cmp(&right.0));
                }
                Ok(entries)
            });
        }
        self.inner.list_kinds(&normalized)
    }

    fn mkdir(&self, path: &[u8], mode: u32) -> Reply<()> {
        let normalized = normalize(path);
        if is_context_path(&normalized) {
            return Reply::Now(Err(read_only_error()));
        }
        self.inner.mkdir(&normalized, mode)
    }

    fn remove(&self, path: &[u8], what: Remove) -> Reply<()> {
        let normalized = normalize(path);
        if is_context_path(&normalized) {
            return Reply::Now(Err(read_only_error()));
        }
        self.inner.remove(&normalized, what)
    }

    fn rename(&self, from: &[u8], to: &[u8]) -> Reply<()> {
        let from_norm = normalize(from);
        let to_norm = normalize(to);
        if is_context_path(&from_norm) || is_context_path(&to_norm) {
            return Reply::Now(Err(read_only_error()));
        }
        self.inner.rename(&from_norm, &to_norm)
    }

    fn symlink(&self, target: &[u8], link: &[u8]) -> Reply<()> {
        let link_norm = normalize(link);
        if is_context_path(&link_norm) {
            return Reply::Now(Err(read_only_error()));
        }
        self.inner.symlink(target, &link_norm)
    }

    fn read_link(&self, path: &[u8]) -> Reply<Vec<u8>> {
        let normalized = normalize(path);
        if is_context_path(&normalized) {
            return Reply::Now(Err(io::ErrorKind::InvalidInput.into()));
        }
        self.inner.read_link(&normalized)
    }

    fn hard_link(&self, existing: &[u8], link: &[u8]) -> Reply<()> {
        let existing_norm = normalize(existing);
        let link_norm = normalize(link);
        if is_context_path(&existing_norm) || is_context_path(&link_norm) {
            return Reply::Now(Err(read_only_error()));
        }
        self.inner.hard_link(&existing_norm, &link_norm)
    }

    fn links(&self, path: &[u8], follow: bool) -> Option<Links> {
        let normalized = normalize(path);
        if is_context_path(&normalized) {
            return None;
        }
        self.inner.links(&normalized, follow)
    }

    fn set_mode(&self, path: &[u8], mode: u32) -> Reply<()> {
        let normalized = normalize(path);
        if is_context_path(&normalized) {
            return Reply::Now(Err(read_only_error()));
        }
        self.inner.set_mode(&normalized, mode)
    }

    fn set_mtime(&self, path: &[u8], mtime_ns: i64) -> Reply<()> {
        let normalized = normalize(path);
        if is_context_path(&normalized) {
            return Reply::Now(Err(read_only_error()));
        }
        self.inner.set_mtime(&normalized, mtime_ns)
    }

    fn upload(&self, path: &[u8], sha256: [u8; SHA256_BYTES]) -> Reply<Box<dyn FileUpload>> {
        let normalized = normalize(path);
        if is_context_path(&normalized) {
            return Reply::Now(Err(read_only_error()));
        }
        self.inner.upload(&normalized, sha256)
    }

    fn download(&self, path: &[u8], limit: u64) -> Reply<FileDownload> {
        let normalized = normalize(path);
        if is_context_path(&normalized) {
            return Reply::Now(Err(io::ErrorKind::Unsupported.into()));
        }
        self.inner.download(&normalized, limit)
    }

    fn write_files(&self, files: &[WholeFile<'_>], dir_mode: u32) -> Reply<Wrote> {
        if files
            .iter()
            .any(|file| is_context_path(&normalize(file.path)))
        {
            return Reply::Now(Err(read_only_error()));
        }
        self.inner.write_files(files, dir_mode)
    }

    fn answers_now(&self) -> bool {
        self.inner.answers_now()
    }
}
