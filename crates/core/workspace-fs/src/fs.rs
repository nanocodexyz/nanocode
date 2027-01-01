use crate::{
    model::{Caps, Change, Digest, Entry, MODE_BITS, Manifest, Op, Refusal, parent},
    sim::{Mutation, mutated},
    store::{Batch, Blob, Failure, Store},
};
use nanocode_bytes::{Bytes, BytesMut};
use nanocode_digest::Sha256;
use nanocode_shell::{
    FileDownload, FileSystem, FileUpload, Kind, Links, Machine, Remove, Reply, SHA256_BYTES, Stat,
    WholeFile, Write, Wrote, normalize,
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    io,
    num::NonZeroUsize,
    rc::Rc,
    sync::Arc,
};

pub const SYMLINK_HOPS: u32 = 40;
const FILE_MODE: u32 = 0o644;
const ROOT_MODE: u32 = 0o755;
const LINK_MODE: u32 = 0o777;

struct Inner {
    store: Arc<dyn Store>,
    workspace: String,
    caps: Caps,
    machine: Rc<dyn Machine>,
    manifest: RefCell<Manifest>,
    blobs: RefCell<BTreeMap<Digest, Blob>>,
    tail: RefCell<Option<(Digest, Sha256)>>,
}

#[derive(Clone)]
pub struct WorkspaceFs {
    inner: Rc<Inner>,
}

pub struct Upload {
    fs: WorkspaceFs,
    path: Vec<u8>,
    expected: Digest,
    mode: Option<u32>,
    hasher: Sha256,
    data: BytesMut,
    size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Download {
    pub digest: Digest,
    pub mode: u32,
    pub mtime_ns: i64,
    pub bytes: Bytes,
}

impl Download {
    pub fn chunks(&self, chunk: NonZeroUsize) -> impl Iterator<Item = Bytes> + '_ {
        let chunk = chunk.get();
        (0..self.bytes.len())
            .step_by(chunk)
            .map(move |at| self.bytes.slice(at..self.bytes.len().min(at + chunk)))
    }
}

fn invalid(why: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, why)
}

fn missing<T>() -> io::Result<T> {
    Err(io::ErrorKind::NotFound.into())
}

fn key(path: &[u8]) -> io::Result<String> {
    let path = normalize(path);
    let text = std::str::from_utf8(&path).map_err(|_| invalid("workspace paths are UTF-8"))?;
    Ok(text.trim_start_matches('/').to_owned())
}

fn plain(manifest: &Manifest, path: &str) -> bool {
    if path.is_empty() {
        return true;
    }
    if !manifest.has_symlinks() {
        return path.split('/').all(|part| !matches!(part, "" | "." | ".."));
    }
    let mut end = 0;
    for part in path.split('/') {
        if matches!(part, "" | "." | "..") {
            return false;
        }
        end += part.len();
        if matches!(manifest.get(&path[..end]), Some(Entry::Symlink { .. })) {
            return false;
        }
        end += 1;
    }
    true
}

fn resolve(manifest: &Manifest, path: &str, follow: bool) -> io::Result<String> {
    if plain(manifest, path) {
        return Ok(path.to_owned());
    }
    let push_parts = |rest: &mut Vec<String>, s: &str| {
        rest.extend(
            s.split('/')
                .filter(|part| !part.is_empty())
                .rev()
                .map(str::to_owned),
        );
    };
    let mut rest = Vec::new();
    push_parts(&mut rest, path);
    let mut found: Vec<String> = Vec::new();
    let mut hops = 0;
    while let Some(part) = rest.pop() {
        match part.as_str() {
            "." => continue,
            ".." => {
                found.pop();
                continue;
            }
            _ => found.push(part),
        }
        let Some(Entry::Symlink { target, .. }) = manifest.get(&found.join("/")) else {
            continue;
        };
        if rest.is_empty() && !follow {
            break;
        }
        hops += 1;
        if hops > SYMLINK_HOPS {
            return Err(io::Error::other("Too many levels of symbolic links"));
        }
        found.pop();
        if target.starts_with('/') {
            found.clear();
        }
        push_parts(&mut rest, target);
    }
    Ok(found.join("/"))
}

const fn stat_of(entry: &Entry) -> Stat {
    match entry {
        Entry::File {
            size,
            mode,
            mtime_ns,
            ..
        } => Stat {
            kind: Kind::File,
            size: *size,
            mode: *mode,
            mtime_ns: *mtime_ns,
        },
        Entry::Dir { mode, mtime_ns } => Stat {
            kind: Kind::Dir,
            size: 0,
            mode: *mode,
            mtime_ns: *mtime_ns,
        },
        Entry::Symlink { target, mtime_ns } => Stat {
            kind: Kind::Symlink,
            size: target.len() as u64,
            mode: LINK_MODE,
            mtime_ns: *mtime_ns,
        },
    }
}

fn dir_exists(manifest: &Manifest, path: &str) -> io::Result<()> {
    let Some(dir) = parent(path) else {
        return Ok(());
    };
    let dir = resolve(manifest, dir, true)?;
    if dir.is_empty() {
        return Ok(());
    }
    match manifest.get(&dir) {
        Some(Entry::Dir { .. }) => Ok(()),
        Some(_) => Err(io::ErrorKind::NotADirectory.into()),
        None => missing(),
    }
}

fn touch(ops: &mut Vec<Op>, path: &str, mtime_ns: i64) {
    if let Some(dir) = parent(path) {
        ops.push(Op::SetMtime {
            path: dir.to_owned(),
            mtime_ns,
        });
    }
}

fn op_touched(op: Op, paths: &[&str], now: i64) -> Vec<Op> {
    let mut ops = vec![op];
    for path in paths {
        touch(&mut ops, path, now);
    }
    ops
}

fn plan(
    manifest: &Manifest,
    caps: &Caps,
    paths: impl Iterator<Item = io::Result<String>>,
) -> Vec<(String, Vec<String>, Option<u32>)> {
    let mut files = Vec::new();
    let mut ops = 0;
    let (mut written, mut made) = (BTreeSet::new(), BTreeSet::new());
    for path in paths {
        let Ok(path) = path else { break };
        if path.is_empty()
            || written.contains(&path)
            || made.contains(&path)
            || !resolve(manifest, &path, true).is_ok_and(|found| found == path)
        {
            break;
        }
        let held = match manifest.get(&path) {
            None => None,
            Some(Entry::File { mode, .. }) => Some(*mode),
            Some(_) => break,
        };
        let mut missing = Vec::new();
        let mut at = parent(&path);
        let mut clear = true;
        while let Some(dir) = at {
            if made.contains(dir) {
                break;
            }
            if written.contains(dir) {
                clear = false;
                break;
            }
            match manifest.get(dir) {
                Some(Entry::Dir { .. }) => break,
                Some(_) => {
                    clear = false;
                    break;
                }
                None => missing.push(dir.to_owned()),
            }
            at = parent(dir);
        }
        let more = 2 * (missing.len() + 1);
        if !clear || ops + more > caps.ops {
            break;
        }
        ops += more;
        missing.reverse();
        made.extend(missing.iter().cloned());
        written.insert(path.clone());
        files.push((path, missing, held));
    }
    files
}

impl WorkspaceFs {
    pub async fn open(
        store: Arc<dyn Store>,
        workspace: impl Into<String>,
        caps: Caps,
        machine: Rc<dyn Machine>,
    ) -> io::Result<Self> {
        let workspace = workspace.into();
        let manifest = store.load(&workspace).await?;
        Ok(Self {
            inner: Rc::new(Inner {
                store,
                workspace,
                caps,
                machine,
                manifest: RefCell::new(manifest),
                blobs: RefCell::new(BTreeMap::new()),
                tail: RefCell::new(None),
            }),
        })
    }

    #[must_use]
    pub fn manifest(&self) -> Manifest {
        self.inner.manifest.borrow().clone()
    }

    #[must_use]
    pub fn version(&self) -> u64 {
        self.inner.version()
    }

    #[must_use]
    pub fn workspace(&self) -> &str {
        &self.inner.workspace
    }

    #[must_use]
    pub fn caps(&self) -> Caps {
        self.inner.caps
    }

    pub async fn refresh(&self) -> io::Result<u64> {
        self.inner.reload().await
    }

    pub async fn commit(&self, ops: Vec<Op>, fresh: Vec<Blob>) -> io::Result<u64> {
        self.inner.commit(&ops, fresh).await
    }

    pub async fn bytes(&self, path: &[u8]) -> io::Result<Bytes> {
        self.inner.file(path).await.map(|(_, bytes)| bytes)
    }

    #[must_use]
    pub fn upload(&self, path: &[u8], expected: Digest, mode: u32) -> Upload {
        Upload {
            fs: self.clone(),
            path: path.to_vec(),
            expected,
            mode: Some(mode),
            hasher: Sha256::new(),
            data: BytesMut::new(),
            size: 0,
        }
    }

    pub async fn download(&self, path: &[u8]) -> io::Result<Download> {
        let (entry, bytes) = self.inner.file(path).await?;
        let Entry::File {
            digest,
            mode,
            mtime_ns,
            ..
        } = entry
        else {
            unreachable!("file() answers files only");
        };
        Ok(Download {
            digest,
            mode,
            mtime_ns,
            bytes,
        })
    }

    fn commit_ops(&self, build: impl Fn(&Inner) -> io::Result<Vec<Op>> + 'static) -> Reply<()> {
        later_retrying(&self.inner, async move |inner| {
            let ops = build(inner)?;
            inner.commit(&ops, Vec::new()).await.map(drop)
        })
    }
}

impl Upload {
    pub fn push(&mut self, chunk: &[u8]) -> io::Result<()> {
        let size = self.size + chunk.len() as u64;
        let max = self.fs.inner.caps.file_bytes;
        if size > max {
            return Err(Refusal::FileTooLarge {
                path: String::from_utf8_lossy(&self.path).into_owned(),
                size,
                max,
            }
            .into());
        }
        self.size = size;
        self.hasher.update(chunk);
        self.data.extend_from_slice(chunk);
        Ok(())
    }

    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }

    #[must_use]
    pub fn digest(&self) -> Digest {
        Digest(self.hasher.finalize())
    }

    pub async fn finish(self) -> io::Result<u64> {
        let digest = self.digest();
        if digest != self.expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "uploaded bytes hash to {}, not the expected {}",
                    digest.hex(),
                    self.expected.hex()
                ),
            ));
        }
        let inner = &self.fs.inner;
        let path = key(&self.path)?;
        let blob = Blob::verified(digest, self.data.freeze())?;
        let (mode, size) = (self.mode, self.size);
        inner
            .retrying(async || {
                let now = inner.now();
                let ops = {
                    let manifest = inner.manifest.borrow();
                    let resolved = resolve(&manifest, &path, true)?;
                    if resolved.is_empty() {
                        return Err(io::ErrorKind::IsADirectory.into());
                    }
                    dir_exists(&manifest, &resolved)?;
                    let mode = match (mode, manifest.get(&resolved)) {
                        (_, Some(Entry::Dir { .. })) => {
                            return Err(io::ErrorKind::IsADirectory.into());
                        }
                        (Some(mode), _) => mode,
                        (None, Some(Entry::File { mode, .. })) => *mode,
                        (None, _) => FILE_MODE,
                    };
                    let op = Op::Put {
                        path: resolved.clone(),
                        digest: *blob.digest(),
                        size,
                        mode: mode & MODE_BITS,
                        mtime_ns: now,
                    };
                    op_touched(op, &[&resolved], now)
                };
                inner.commit(&ops, vec![blob.clone()]).await
            })
            .await
    }
}

impl FileUpload for Upload {
    fn push(&mut self, chunk: &[u8]) -> io::Result<()> {
        Self::push(self, chunk)
    }

    fn sha256(&self) -> [u8; SHA256_BYTES] {
        self.digest().0
    }

    fn commit(self: Box<Self>) -> Reply<()> {
        Reply::Later(Box::pin(async move { self.finish().await.map(drop) }))
    }
}

impl Inner {
    fn now(&self) -> i64 {
        i64::try_from(self.machine.now().as_nanos()).unwrap_or(i64::MAX)
    }

    fn version(&self) -> u64 {
        self.manifest.borrow().version()
    }

    async fn retrying<T>(&self, mut attempt: impl AsyncFnMut() -> io::Result<T>) -> io::Result<T> {
        loop {
            let base = self.version();
            let error = match attempt().await {
                Err(error) if !mutated(Mutation::StaleSurfaces) => error,
                outcome => return outcome,
            };
            let behind = match error.get_ref().and_then(|e| e.downcast_ref::<Failure>()) {
                Some(Failure::Refused(Refusal::Stale { .. })) => true,
                Some(Failure::Missing(_)) => self.reload().await.is_ok(),
                _ => false,
            };
            if !behind || self.version() <= base {
                return Err(error);
            }
        }
    }

    async fn reload(&self) -> io::Result<u64> {
        let manifest = self.store.load(&self.workspace).await?;
        let version = manifest.version();
        let held = self.version();
        if version < held {
            return Ok(held);
        }
        self.blobs
            .borrow_mut()
            .retain(|digest, _| manifest.holds(digest));
        *self.manifest.borrow_mut() = manifest;
        Ok(version)
    }

    async fn commit(&self, ops: &[Op], fresh: Vec<Blob>) -> io::Result<u64> {
        let change = {
            let manifest = self.manifest.borrow();
            manifest.apply(manifest.version(), ops, &self.caps)?
        };
        let fresh: BTreeMap<Digest, Blob> = fresh
            .into_iter()
            .map(|blob| (*blob.digest(), blob))
            .collect();
        let batch = {
            let cached = self.blobs.borrow();
            Batch::new(change, |digest| {
                fresh.get(digest).or_else(|| cached.get(digest)).cloned()
            })
            .map_err(Failure::Missing)?
        };
        match self.store.commit(&self.workspace, &batch).await {
            Ok(version) => {
                assert_eq!(
                    version,
                    batch.change().version,
                    "a store commits the next version"
                );
                {
                    let mut blobs = self.blobs.borrow_mut();
                    for blob in batch.blobs() {
                        blobs.insert(*blob.digest(), blob.clone());
                    }
                    for digest in &batch.change().dropped {
                        blobs.remove(digest);
                    }
                }
                self.advance(batch.change()).await;
                Ok(version)
            }
            Err(failure) => {
                if mutated(Mutation::VisibleBeforeCommit) {
                    self.advance(batch.change()).await;
                    return Err(failure.into());
                }
                if mutated(Mutation::BackendFailureAcked) && matches!(failure, Failure::Backend(_))
                {
                    self.advance(batch.change()).await;
                    return Ok(batch.change().version);
                }
                if mutated(Mutation::StaleRetryOverwrites)
                    && matches!(failure, Failure::Refused(Refusal::Stale { .. }))
                {
                    self.reload().await?;
                    return Box::pin(self.commit(ops, batch.blobs().to_vec())).await;
                }
                if matches!(
                    failure,
                    Failure::Refused(Refusal::Stale { .. }) | Failure::Backend(_)
                ) {
                    let _ = self.reload().await;
                }
                Err(failure.into())
            }
        }
    }

    async fn advance(&self, change: &Change) {
        if self.version() == change.base {
            self.manifest.borrow_mut().advance(change);
        } else {
            let _ = self.reload().await;
        }
    }

    async fn blob(&self, digest: &Digest) -> Result<Bytes, Failure> {
        if let Some(blob) = self.blobs.borrow().get(digest) {
            return Ok(blob.bytes().clone());
        }
        let blob = self.store.blob(digest).await?;
        if blob.digest() != digest {
            return Err(Failure::Missing(*digest));
        }
        let bytes = blob.bytes().clone();
        if self.manifest.borrow().holds(digest) {
            self.blobs.borrow_mut().insert(*digest, blob);
        }
        Ok(bytes)
    }

    fn lookup(&self, path: &[u8], follow: bool) -> io::Result<(String, Option<Entry>)> {
        let path = key(path)?;
        let manifest = self.manifest.borrow();
        let path = resolve(&manifest, &path, follow)?;
        Ok((path.clone(), manifest.get(&path).cloned()))
    }

    fn new_entry_path(&self, path: &[u8]) -> io::Result<String> {
        let (path, entry) = self.lookup(path, false)?;
        if path.is_empty() || entry.is_some() {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        dir_exists(&self.manifest.borrow(), &path)?;
        Ok(path)
    }

    fn dir_path(&self, path: &[u8]) -> io::Result<String> {
        let (path, entry) = self.lookup(path, true)?;
        match entry {
            Some(Entry::Dir { .. }) => Ok(path),
            None if path.is_empty() => Ok(path),
            Some(_) => Err(io::ErrorKind::NotADirectory.into()),
            None => missing(),
        }
    }

    async fn file(&self, path: &[u8]) -> io::Result<(Entry, Bytes)> {
        match self.held(path).await? {
            (entry, Ok(bytes)) => Ok((entry, bytes)),
            (_, Err(Failure::Missing(_))) if !mutated(Mutation::StaleReadSkipsReload) => {
                self.reload().await?;
                let (entry, bytes) = self.held(path).await?;
                Ok((entry, bytes?))
            }
            (_, Err(failure)) => Err(failure.into()),
        }
    }

    async fn file_within(&self, path: &[u8], limit: u64) -> io::Result<(Entry, Bytes)> {
        let (entry, bytes) = self.file(path).await?;
        if entry.size() > limit {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        Ok((entry, bytes))
    }

    async fn held(&self, path: &[u8]) -> io::Result<(Entry, Result<Bytes, Failure>)> {
        match self.lookup(path, true)? {
            (path, _) if path.is_empty() => Err(io::ErrorKind::IsADirectory.into()),
            (_, Some(entry @ Entry::File { digest, .. })) => Ok((entry, self.blob(&digest).await)),
            (_, Some(Entry::Dir { .. })) => Err(io::ErrorKind::IsADirectory.into()),
            (_, Some(Entry::Symlink { .. }) | None) => missing(),
        }
    }

    async fn write_once(&self, path: &[u8], data: &[u8], how: Write) -> io::Result<()> {
        let (path, entry) = self.lookup(path, true)?;
        if path.is_empty() {
            return Err(io::ErrorKind::IsADirectory.into());
        }
        dir_exists(&self.manifest.borrow(), &path)?;
        let mut hasher = Sha256::new();
        let (bytes, mode) = match (entry, how) {
            (Some(Entry::Dir { .. }), _) => return Err(io::ErrorKind::IsADirectory.into()),
            (Some(Entry::Symlink { .. }), _) => return missing(),
            (Some(Entry::File { .. }), Write::New) => {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            (Some(Entry::File { mode, .. }), Write::Replace) => {
                hasher.update(data);
                (Bytes::copy_from_slice(data), mode)
            }
            (
                Some(Entry::File {
                    digest, mode, size, ..
                }),
                Write::Append,
            ) => {
                let grown = size + data.len() as u64;
                if grown > self.caps.file_bytes {
                    return Err(Refusal::FileTooLarge {
                        path,
                        size: grown,
                        max: self.caps.file_bytes,
                    }
                    .into());
                }
                let base = self.version();
                let held = self.blob(&digest).await?;
                let head = self.version();
                if base != head {
                    return Err(Failure::from(Refusal::Stale { base, head }).into());
                }
                let bytes = match self.tail.borrow_mut().take() {
                    Some((last, mut state)) if last == digest => {
                        state.update(data);
                        hasher = state;
                        held.appended(data)
                    }
                    _ => {
                        hasher.update(&held);
                        hasher.update(data);
                        let mut bytes = BytesMut::with_capacity(held.len() + data.len());
                        bytes.extend_from_slice(&held);
                        bytes.extend_from_slice(data);
                        bytes.freeze()
                    }
                };
                (bytes, mode)
            }
            (None, _) => {
                hasher.update(data);
                (Bytes::copy_from_slice(data), FILE_MODE)
            }
        };
        let blob = Blob::hashed(Digest(hasher.finalize()), bytes);
        *self.tail.borrow_mut() = Some((*blob.digest(), hasher));
        let now = self.now();
        let ops = op_touched(
            Op::Put {
                path: path.clone(),
                digest: *blob.digest(),
                size: blob.bytes().len() as u64,
                mode,
                mtime_ns: now,
            },
            &[&path],
            now,
        );
        self.commit(&ops, vec![blob]).await.map(drop)
    }

    async fn write_files_once(
        &self,
        files: &[(String, Bytes, u32)],
        dir_mode: u32,
    ) -> io::Result<Wrote> {
        let planned = plan(
            &self.manifest.borrow(),
            &self.caps,
            files.iter().map(|(path, _, _)| Ok(path.clone())),
        );
        if planned.is_empty() {
            return Ok(Wrote::default());
        }
        let now = self.now();
        let mut ops = Vec::new();
        let mut blobs = Vec::with_capacity(planned.len());
        let mut wrote = Wrote {
            files: planned.len(),
            ..Wrote::default()
        };
        for (at, ((path, dirs, held), (_, data, mode))) in
            planned.into_iter().zip(files).enumerate()
        {
            for dir in dirs {
                ops.push(Op::Mkdir {
                    path: dir.clone(),
                    mode: dir_mode & MODE_BITS,
                    mtime_ns: now,
                });
                touch(&mut ops, &dir, now);
                wrote.made.push(format!("/{dir}").into_bytes());
            }
            if held.is_none() {
                wrote.created.push(at);
            }
            let blob = Blob::new(data.clone());
            ops.push(Op::Put {
                path: path.clone(),
                digest: *blob.digest(),
                size: blob.bytes().len() as u64,
                mode: held.unwrap_or(mode & MODE_BITS),
                mtime_ns: now,
            });
            touch(&mut ops, &path, now);
            blobs.push(blob);
        }
        self.commit(&ops, blobs).await?;
        Ok(wrote)
    }
}

fn later<T: 'static>(
    inner: &Rc<Inner>,
    run: impl AsyncFnOnce(&Inner) -> io::Result<T> + 'static,
) -> Reply<T> {
    let inner = Rc::clone(inner);
    Reply::Later(Box::pin(async move { run(&inner).await }))
}

fn later_retrying<T: 'static>(
    inner: &Rc<Inner>,
    mut run: impl AsyncFnMut(&Inner) -> io::Result<T> + 'static,
) -> Reply<T> {
    later(inner, async move |inner| {
        inner.retrying(async || run(inner).await).await
    })
}

impl FileSystem for WorkspaceFs {
    fn stat(&self, path: &[u8], follow: bool) -> Reply<Stat> {
        Reply::Now(match self.inner.lookup(path, follow) {
            Ok((path, _)) if path.is_empty() => Ok(Stat {
                kind: Kind::Dir,
                size: 0,
                mode: ROOT_MODE,
                mtime_ns: 0,
            }),
            Ok((_, Some(entry))) => Ok(stat_of(&entry)),
            Ok((_, None)) => missing(),
            Err(error) => Err(error),
        })
    }

    fn read(&self, path: &[u8], limit: u64) -> Reply<Bytes> {
        let path = path.to_vec();
        later(&self.inner, async move |inner| {
            inner
                .file_within(&path, limit)
                .await
                .map(|(_, bytes)| bytes)
        })
    }

    fn write(&self, path: &[u8], data: &[u8], how: Write) -> Reply<()> {
        let (path, data) = (path.to_vec(), data.to_vec());
        later_retrying(&self.inner, async move |inner| {
            inner.write_once(&path, &data, how).await
        })
    }

    fn write_files(&self, files: &[WholeFile<'_>], dir_mode: u32) -> Reply<Wrote> {
        let take = plan(
            &self.inner.manifest.borrow(),
            &self.inner.caps,
            files.iter().map(|file| key(file.path)),
        )
        .len();
        if take == 0 {
            return Reply::Now(Ok(Wrote::default()));
        }
        let mut held = Vec::with_capacity(take);
        for file in &files[..take] {
            match key(file.path) {
                Ok(path) => held.push((path, Bytes::copy_from_slice(file.data), file.mode)),
                Err(error) => return Reply::Now(Err(error)),
            }
        }
        later_retrying(&self.inner, async move |inner| {
            inner.write_files_once(&held, dir_mode).await
        })
    }

    fn list(&self, path: &[u8]) -> Reply<Vec<Vec<u8>>> {
        Reply::Now(self.inner.dir_path(path).map(|path| {
            self.inner
                .manifest
                .borrow()
                .children(&path)
                .map(|name| name.as_bytes().to_vec())
                .collect()
        }))
    }

    fn list_kinds(&self, path: &[u8]) -> Reply<Vec<(Vec<u8>, Option<Kind>)>> {
        Reply::Now(self.inner.dir_path(path).map(|path| {
            self.inner
                .manifest
                .borrow()
                .child_entries(&path)
                .into_iter()
                .map(|(name, entry)| (name.as_bytes().to_vec(), Some(stat_of(entry).kind)))
                .collect()
        }))
    }

    fn mkdir(&self, path: &[u8], mode: u32) -> Reply<()> {
        let path = path.to_vec();
        self.commit_ops(move |inner| {
            let path = inner.new_entry_path(&path)?;
            let now = inner.now();
            Ok(op_touched(
                Op::Mkdir {
                    path: path.clone(),
                    mode: mode & MODE_BITS,
                    mtime_ns: now,
                },
                &[&path],
                now,
            ))
        })
    }

    fn remove(&self, path: &[u8], what: Remove) -> Reply<()> {
        let path = path.to_vec();
        self.commit_ops(move |inner| {
            let (path, entry) = inner.lookup(&path, false)?;
            if path.is_empty() {
                return Err(invalid("the workspace root cannot be removed"));
            }
            dir_exists(&inner.manifest.borrow(), &path)?;
            match (entry, what) {
                (None, _) => return missing(),
                (Some(Entry::Dir { .. }), Remove::File) => {
                    return Err(io::ErrorKind::IsADirectory.into());
                }
                (Some(Entry::File { .. } | Entry::Symlink { .. }), Remove::Dir) => {
                    return Err(io::ErrorKind::NotADirectory.into());
                }
                _ => {}
            }
            Ok(op_touched(
                Op::Remove {
                    path: path.clone(),
                    recursive: false,
                },
                &[&path],
                inner.now(),
            ))
        })
    }

    fn rename(&self, from: &[u8], to: &[u8]) -> Reply<()> {
        let (from, to) = (from.to_vec(), to.to_vec());
        self.commit_ops(move |inner| {
            let (from, entry) = inner.lookup(&from, false)?;
            let (to, _) = inner.lookup(&to, false)?;
            if from.is_empty() || to.is_empty() || to.starts_with(&format!("{from}/")) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            if entry.is_none() {
                return missing();
            }
            {
                let manifest = inner.manifest.borrow();
                dir_exists(&manifest, &from)?;
                dir_exists(&manifest, &to)?;
            }
            let touched: &[&str] = if parent(&from) == parent(&to) {
                &[&from]
            } else {
                &[&from, &to]
            };
            Ok(op_touched(
                Op::Move {
                    from: from.clone(),
                    to: to.clone(),
                },
                touched,
                inner.now(),
            ))
        })
    }

    fn symlink(&self, target: &[u8], link: &[u8]) -> Reply<()> {
        let (target, link) = (target.to_vec(), link.to_vec());
        self.commit_ops(move |inner| {
            let target = std::str::from_utf8(&target)
                .map_err(|_| invalid("workspace symlink targets are UTF-8"))?
                .to_owned();
            let path = inner.new_entry_path(&link)?;
            let now = inner.now();
            Ok(op_touched(
                Op::Symlink {
                    path: path.clone(),
                    target,
                    mtime_ns: now,
                },
                &[&path],
                now,
            ))
        })
    }

    fn hard_link(&self, existing: &[u8], link: &[u8]) -> Reply<()> {
        let (existing, link) = (existing.to_vec(), link.to_vec());
        self.commit_ops(move |inner| {
            let (from, entry) = inner.lookup(&existing, false)?;
            match entry {
                _ if from.is_empty() => return Err(io::ErrorKind::PermissionDenied.into()),
                None => return missing(),
                Some(Entry::Dir { .. }) => return Err(io::ErrorKind::PermissionDenied.into()),
                Some(_) => {}
            }
            let to = inner.new_entry_path(&link)?;
            Ok(op_touched(
                Op::Link {
                    from,
                    to: to.clone(),
                },
                &[&to],
                inner.now(),
            ))
        })
    }

    fn links(&self, path: &[u8], follow: bool) -> Option<Links> {
        let (path, entry) = self.inner.lookup(path, follow).ok()?;
        let group = entry?.link()?;
        Some(Links {
            group,
            names: self.inner.manifest.borrow().names(&path),
        })
    }

    fn read_link(&self, path: &[u8]) -> Reply<Vec<u8>> {
        Reply::Now(match self.inner.lookup(path, false) {
            Ok((_, Some(Entry::Symlink { target, .. }))) => Ok(target.into_bytes()),
            Ok((_, Some(_))) => Err(io::ErrorKind::InvalidInput.into()),
            Ok((path, None)) if path.is_empty() => Err(io::ErrorKind::InvalidInput.into()),
            Ok((_, None)) => missing(),
            Err(error) => Err(error),
        })
    }

    fn set_mode(&self, path: &[u8], mode: u32) -> Reply<()> {
        let path = path.to_vec();
        self.commit_ops(move |inner| match inner.lookup(&path, true)? {
            (path, _) if path.is_empty() => Err(invalid("the workspace root keeps its mode")),
            (path, Some(Entry::File { .. } | Entry::Dir { .. })) => Ok(vec![Op::SetMode {
                path,
                mode: mode & MODE_BITS,
            }]),
            (_, Some(Entry::Symlink { .. }) | None) => missing(),
        })
    }

    fn set_mtime(&self, path: &[u8], mtime_ns: i64) -> Reply<()> {
        let path = path.to_vec();
        self.commit_ops(move |inner| match inner.lookup(&path, true)? {
            (path, _) if path.is_empty() => Err(invalid("the workspace root keeps its time")),
            (path, Some(_)) => Ok(vec![Op::SetMtime { path, mtime_ns }]),
            (_, None) => missing(),
        })
    }

    fn upload(&self, path: &[u8], sha256: [u8; SHA256_BYTES]) -> Reply<Box<dyn FileUpload>> {
        let mut upload = Self::upload(self, path, Digest(sha256), FILE_MODE);
        upload.mode = None;
        Reply::Now(Ok(Box::new(upload)))
    }

    fn download(&self, path: &[u8], limit: u64) -> Reply<FileDownload> {
        let path = path.to_vec();
        later(&self.inner, async move |inner| {
            let (entry, bytes) = inner.file_within(&path, limit).await?;
            let Entry::File { digest, .. } = entry else {
                unreachable!("file() answers files only");
            };
            Ok(FileDownload {
                bytes,
                sha256: digest.0,
            })
        })
    }

    fn answers_now(&self) -> bool {
        mutated(Mutation::AnswersNow)
    }
}
