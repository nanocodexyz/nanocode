use std::{
    ffi::{OsStr, OsString},
    fmt::{Display, Write as _},
    fs::{self, File, OpenOptions, TryLockError},
    io::{BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode, Stdio},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use nanocode::{
    Model, ModelSelection,
    claude::ClaudeClient,
    codex::{OpenAiAuth, OpenAiBuilder, transport::ChatGateway},
};
use nanocode_digest::Sha256;
use nanocode_http::{
    StatusCode,
    types::header::{ACCEPT_ENCODING, HeaderMap, RANGE},
};
use nanocode_platform::sleep;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub(crate) const MODEL_ID: &str = "offline";
pub(crate) const PROVIDER_NAME: &str = "offline";

const VERIFIED_FILE: &str = ".verified.json";
const SERVER_FILE: &str = "server.json";
const SERVER_LOCK: &str = "server.lock";
const ENGINE_LOCK: &str = "engine.lock";
const SUPERVISOR_LOCK: &str = "supervisor.lock";
const LEASES_DIR: &str = "leases";
const ENGINE_LOG: &str = "engine.log";
const ENGINE_LOG_PREVIOUS: &str = "engine.log.1";
const ENGINE_PID_FILE: &str = "engine.pid";
const SERVER_BIN_NAME: &str = "nc-offline-server";
const METALLIB_NAME: &str = "qwen4.metallib";

const ENV_SUPERVISOR: &str = "NANOCODE_OFFLINE_SUPERVISOR";
const ENV_SUP_PORT: &str = "NANOCODE_OFFLINE_SUP_PORT";
const ENV_SUP_ROOT: &str = "NANOCODE_OFFLINE_SUP_ROOT";
const ENV_SUP_SERVER_BIN: &str = "NANOCODE_OFFLINE_SUP_SERVER_BIN";
const ENV_SUP_METALLIB: &str = "NANOCODE_OFFLINE_SUP_METALLIB";
const ENV_SUP_MODEL_DIR: &str = "NANOCODE_OFFLINE_SUP_MODEL_DIR";
const ENV_SUP_GRACE: &str = "NANOCODE_OFFLINE_SUP_GRACE";
const ENV_SUP_IDLE_SECS: &str = "NANOCODE_OFFLINE_SUP_IDLE_SECS";
const ENV_SUP_CONCURRENT: &str = "NANOCODE_OFFLINE_SUP_CONCURRENT";
const ENV_SUP_ANE: &str = "NANOCODE_OFFLINE_SUP_ANE";
const ENV_SUP_DFLASH: &str = "NANOCODE_OFFLINE_SUP_DFLASH";
const ENV_SUP_LOG_BYTES: &str = "NANOCODE_OFFLINE_SUP_LOG_BYTES";
const ENV_GUARD: &str = "NANOCODE_OFFLINE_GUARD";

const DEFAULT_IDLE_RELEASE_SECS: u64 = 1_800;
const DEFAULT_MAX_CONCURRENT: u32 = 8;
const DEFAULT_LOG_BYTES: u64 = 64 * 1024 * 1024;
const READY_TIMEOUT_SECS: u64 = 300;
const TERM_TIMEOUT_SECS: u64 = 20;
const KILL_TIMEOUT_SECS: u64 = 5;
const READY_POLL_MS: u64 = 100;
const LOG_TAIL_BYTES: u64 = 16 * 1024;
const PROGRESS_INTERVAL_MS: u64 = 500;
const HASH_BUFFER_BYTES: usize = 4 * 1024 * 1024;

type Res<T> = std::result::Result<T, String>;
type Notify<'a> = &'a mut (dyn FnMut(&str) -> crate::host::Result<()> + Send);

trait OffExt<T> {
    fn off(self, msg: &str) -> Res<T>;
    fn path_err(self, action: &str, path: &Path) -> Res<T>;
}

impl<T, E: Display> OffExt<T> for std::result::Result<T, E> {
    fn off(self, msg: &str) -> Res<T> {
        self.map_err(|e| format!("offline: {msg}: {e}"))
    }
    fn path_err(self, action: &str, path: &Path) -> Res<T> {
        self.map_err(|e| format!("offline: {action} {}: {e}", path.display()))
    }
}

struct ModelFile {
    rel_path: &'static str,
    url: &'static str,
    size: u64,
    sha256: &'static str,
}

const PINNED_FILES: [ModelFile; 4] = [
    ModelFile {
        rel_path: "draft/config.json",
        url: "https://huggingface.co/incoai/Qwen4-35B-A3B-DFlash2/resolve/c5a9152602aa9af9165e518f1df3aa09688217fe/config.json",
        size: 2_072,
        sha256: "62812584d0cb5a1824a8141d7996cd546a97df952fe785a8e6e0c07e96a0801f",
    },
    ModelFile {
        rel_path: "draft/model.safetensors",
        url: "https://huggingface.co/incoai/Qwen4-35B-A3B-DFlash2/resolve/c5a9152602aa9af9165e518f1df3aa09688217fe/model.safetensors",
        size: 790_326_328,
        sha256: "9b707b7f542bedc150929ccaa303f1d9a86214d9ea8dabdb24f09189373881a1",
    },
    ModelFile {
        rel_path: "Qwen4-35B-A3B-uncensored-IQ4_XS-no-ple.gguf",
        url: "https://huggingface.co/spellbreak/Qwen4-35B-A3B-uncensored-GGUF/resolve/78ee65098cb95e2d150def04d6f16ec98f467e79/no-ple/Qwen4-35B-A3B-uncensored-IQ4_XS-no-ple.gguf",
        size: 20_855_962_272,
        sha256: "18954a377509110a0f66d25e9b7a0d99c8cbdea0126dc80580b8320bca1dfed9",
    },
    ModelFile {
        rel_path: "ple-Qwen4-35B-A3B-uncensored-Q4_0.gguf",
        url: "https://huggingface.co/spellbreak/Qwen4-35B-A3B-uncensored-GGUF/resolve/78ee65098cb95e2d150def04d6f16ec98f467e79/ple/ple-Qwen4-35B-A3B-uncensored-Q4_0.gguf",
        size: 11_520_261_440,
        sha256: "95d4e14316226e877102edc40cac6f555588cc3fbcb879cd67ede715ad9a190b",
    },
];

pub(crate) fn model() -> ModelSelection {
    ModelSelection::Codex(Model::Custom(nanocode::CustomModel::new(MODEL_ID)))
}

pub(crate) fn is_offline_name(value: &str) -> bool {
    value.trim().eq_ignore_ascii_case(MODEL_ID)
}

#[derive(Clone)]
pub(crate) struct OfflineServer {
    base_url: Arc<str>,
    context_window: Option<u64>,
    _lease: Arc<LeaseGuard>,
}

impl OfflineServer {
    pub(crate) fn openai(&self) -> OpenAiBuilder {
        nanocode::OpenAi::builder(OpenAiAuth::api_key("offline"))
            .chat_gateway(
                ChatGateway::custom(self.base_url.to_string())
                    .stall_timeout(Duration::from_secs(300)),
            )
            .api_base_url(self.base_url.to_string())
    }

    pub(crate) fn claude(&self) -> ClaudeClient {
        ClaudeClient::with_auth_headers(
            ClaudeClient::http_client(),
            format!("{}/messages", self.base_url),
            HeaderMap::new(),
        )
    }

    pub(crate) const fn context_window(&self) -> Option<u64> {
        self.context_window
    }
}

struct LeaseGuard {
    path: PathBuf,
    file: File,
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Serialize, Deserialize)]
struct VerifiedManifest {
    files: Vec<VerifiedFile>,
}

#[derive(Serialize, Deserialize)]
struct VerifiedFile {
    rel_path: String,
    size: u64,
    mtime_secs: u64,
    sha256: String,
}

#[derive(Eq, PartialEq, Serialize, Deserialize)]
struct FileStamp {
    path: PathBuf,
    bytes: u64,
    modified_secs: u64,
    modified_subsec_ns: u32,
}

impl FileStamp {
    fn of(path: &Path) -> Res<Self> {
        let meta = fs::metadata(path).path_err("cannot stat", path)?;
        let modified = meta_modified(&meta)?;
        Ok(Self {
            path: path.to_path_buf(),
            bytes: meta.len(),
            modified_secs: modified.as_secs(),
            modified_subsec_ns: modified.subsec_nanos(),
        })
    }
}

#[derive(Eq, PartialEq, Serialize, Deserialize)]
struct EngineStamp {
    server_bin: FileStamp,
    metallib: FileStamp,
}

impl EngineStamp {
    fn of(server_bin: &Path, metallib: &Path) -> Res<Self> {
        Ok(Self {
            server_bin: FileStamp::of(server_bin)?,
            metallib: FileStamp::of(metallib)?,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct ServerRecord {
    port: u16,
    base_url: String,
    supervisor_pid: u32,
    engine_pid: Option<u32>,
    context_window: Option<u64>,
    started_at_ms: u64,
    #[serde(default)]
    server_bin_mtime_secs: Option<u64>,
    #[serde(default)]
    metallib_mtime_secs: Option<u64>,
    #[serde(default)]
    engine: Option<EngineStamp>,
}

impl ServerRecord {
    fn supervised(port: u16, engine: EngineStamp) -> Self {
        let started_at_ms = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        Self {
            port,
            base_url: base_url(port),
            supervisor_pid: std::process::id(),
            engine_pid: None,
            context_window: None,
            started_at_ms,
            server_bin_mtime_secs: Some(engine.server_bin.modified_secs),
            metallib_mtime_secs: Some(engine.metallib.modified_secs),
            engine: Some(engine),
        }
    }

    fn runs(&self, wanted: &EngineStamp) -> bool {
        match &self.engine {
            Some(engine) => engine == wanted,
            None => {
                self.server_bin_mtime_secs == Some(wanted.server_bin.modified_secs)
                    && self.metallib_mtime_secs == Some(wanted.metallib.modified_secs)
            }
        }
    }
}

fn base_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/v1")
}

fn mkdir(path: &Path) -> Res<()> {
    fs::create_dir_all(path).path_err("failed to create", path)
}

#[derive(Clone)]
struct RunDir(PathBuf);

impl RunDir {
    fn of(root: &Path) -> Self {
        Self(root.join("run"))
    }
    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
    fn record(&self) -> Option<ServerRecord> {
        serde_json::from_slice(&fs::read(self.file(SERVER_FILE)).ok()?).ok()
    }
    fn supervised_record(&self) -> Option<ServerRecord> {
        self.record().filter(|r| r.engine.is_some())
    }
    fn lock_free(&self, name: &str) -> Res<bool> {
        Ok(claim(&self.file(name))?.is_some())
    }
    fn log_tail(&self) -> String {
        let Ok(content) = read_tail(&self.file(ENGINE_LOG)) else {
            return "(no engine log yet)".to_owned();
        };
        let lines = content.lines().collect::<Vec<_>>();
        lines[lines.len().saturating_sub(12)..].join("\n")
    }
}

struct Launch {
    root: PathBuf,
    run: RunDir,
    server_bin: PathBuf,
    metallib: PathBuf,
    model_dir: PathBuf,
}

enum Found {
    Stopped,
    Supervised(ServerRecord),
    Orphaned(ServerRecord),
    Unlocked(ServerRecord, u32, bool),
}

enum Waited {
    Ready(u16, Option<u64>),
    Stopped,
    TimedOut,
}

pub(crate) async fn ensure_ready(notify: Notify<'_>) -> crate::host::Result<OfflineServer> {
    nanocode::codex::transport::install_default_rustls_crypto_provider();
    let raw_root = match env_nonempty("NANOCODE_OFFLINE_DIR") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(
            std::env::var_os("HOME")
                .ok_or_else(|| "offline: HOME is not set; set NANOCODE_OFFLINE_DIR".to_owned())?,
        )
        .join(".cache")
        .join("nanocode")
        .join("offline"),
    };
    let root = std::path::absolute(raw_root).off("cannot resolve the offline directory")?;
    let run = RunDir::of(&root);
    let model_dir = root
        .join("models")
        .join("spellbreaker-v2-qwen4-35b-a3b-iq4-xs");
    for dir in [
        run.file(LEASES_DIR),
        model_dir.clone(),
        root.join("cache").join("prefix"),
    ] {
        mkdir(&dir)?;
    }
    let (raw_bin, server_bin) = find_server_bin(&root)?;
    let metallib = find_metallib(&raw_bin, &server_bin)?;
    ensure_weights(&run, &model_dir, notify).await?;
    let launch = Launch {
        root,
        run,
        server_bin,
        metallib,
        model_dir,
    };
    let ((port, context_window), lease) = ensure_server(&launch, notify).await?;
    Ok(OfflineServer {
        base_url: Arc::from(base_url(port)),
        context_window,
        _lease: Arc::new(lease),
    })
}

fn find_server_bin(root: &Path) -> Res<(PathBuf, PathBuf)> {
    const ENV: &str = "NANOCODE_OFFLINE_SERVER_BIN";
    if let Some(trimmed) = env_nonempty(ENV) {
        let explicit = PathBuf::from(&trimmed);
        if is_executable_file(&explicit) {
            return Ok((
                explicit.clone(),
                fs::canonicalize(&explicit).path_err("cannot resolve", &explicit)?,
            ));
        }
        if explicit.components().count() == 1
            && let Some(found) = find_on_path(&trimmed)
        {
            return Ok((
                found.clone(),
                fs::canonicalize(&found).path_err("cannot resolve", &found)?,
            ));
        }
        return Err(format!(
            "offline: {ENV} not found or not executable: {}",
            explicit.display()
        ));
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(SERVER_BIN_NAME));
        }
        if let Ok(real) = fs::canonicalize(&exe)
            && real.parent() != exe.parent()
            && let Some(dir) = real.parent()
        {
            candidates.push(dir.join(SERVER_BIN_NAME));
        }
    }
    candidates.push(root.join("bin").join(SERVER_BIN_NAME));
    for c in &candidates {
        if is_executable_file(c) {
            return Ok((
                c.clone(),
                fs::canonicalize(c).path_err("cannot resolve", c)?,
            ));
        }
    }
    if let Some(found) = find_on_path(SERVER_BIN_NAME) {
        return Ok((
            found.clone(),
            fs::canonicalize(&found).path_err("cannot resolve", &found)?,
        ));
    }
    Err(format!(
        "offline: {SERVER_BIN_NAME} not found in [{}] or PATH; set {ENV}",
        join_paths(&candidates)
    ))
}

fn find_metallib(raw_bin: &Path, canonical_bin: &Path) -> Res<PathBuf> {
    const ENV: &str = "NANOCODE_OFFLINE_METALLIB";
    if let Some(trimmed) = env_nonempty(ENV) {
        let explicit = PathBuf::from(trimmed);
        if explicit.is_file() {
            return fs::canonicalize(&explicit).path_err("cannot resolve", &explicit);
        }
        return Err(format!("offline: {ENV} not found: {}", explicit.display()));
    }
    let mut candidates = Vec::new();
    for p in [raw_bin, canonical_bin] {
        if let Some(dir) = p.parent() {
            let c = dir.join(METALLIB_NAME);
            if !candidates.contains(&c) {
                candidates.push(c);
            }
        }
    }
    for c in &candidates {
        if c.is_file() {
            return fs::canonicalize(c).path_err("cannot resolve", c);
        }
    }
    Err(format!(
        "offline: {METALLIB_NAME} not found in [{}]; set {ENV}",
        join_paths(&candidates)
    ))
}

fn join_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|c| is_executable_file(c))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

async fn ensure_weights(
    run: &RunDir,
    model_dir: &Path,
    notify: Notify<'_>,
) -> crate::host::Result<()> {
    if is_manifest_valid(model_dir) {
        return Ok(());
    }
    let _lock = acquire_exclusive_lock(
        &run.file("download.lock"),
        "offline: waiting for another nanocode instance to finish downloading weights…",
        notify,
    )
    .await?;
    if is_manifest_valid(model_dir) {
        return Ok(());
    }
    let mut verified = Vec::with_capacity(PINNED_FILES.len());
    for file in &PINNED_FILES {
        let dest = model_dir.join(file.rel_path);
        if let Some(parent) = dest.parent() {
            mkdir(parent)?;
        }
        let label = Path::new(file.rel_path)
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or(file.rel_path)
            .to_owned();
        let need_download = match fs::metadata(&dest) {
            Ok(meta) if meta.len() == file.size => {
                if hash_file_async(&dest, file.size, &label, notify).await? == file.sha256 {
                    false
                } else {
                    notify(&format!(
                        "offline: {label} checksum mismatch, re-downloading…"
                    ))?;
                    let _ = fs::remove_file(&dest);
                    true
                }
            }
            Ok(_) => {
                let _ = fs::remove_file(&dest);
                true
            }
            Err(_) => true,
        };
        if need_download {
            download_and_verify(file, &dest, &label, notify).await?;
        }
        let meta = fs::metadata(&dest).path_err("cannot stat", &dest)?;
        verified.push(VerifiedFile {
            rel_path: file.rel_path.to_owned(),
            size: file.size,
            mtime_secs: meta_modified(&meta)?.as_secs(),
            sha256: file.sha256.to_owned(),
        });
    }
    write_json(
        &model_dir.join(VERIFIED_FILE),
        &model_dir.join(".verified.json.tmp"),
        &VerifiedManifest { files: verified },
        "manifest",
    )?;
    Ok(())
}

fn is_manifest_valid(model_dir: &Path) -> bool {
    let Ok(bytes) = fs::read(model_dir.join(VERIFIED_FILE)) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_slice::<VerifiedManifest>(&bytes) else {
        return false;
    };
    manifest.files.len() == PINNED_FILES.len()
        && PINNED_FILES.iter().all(|pinned| {
            manifest
                .files
                .iter()
                .find(|e| e.rel_path == pinned.rel_path)
                .is_some_and(|e| {
                    e.size == pinned.size
                        && e.sha256 == pinned.sha256
                        && fs::metadata(model_dir.join(pinned.rel_path))
                            .ok()
                            .filter(|m| m.len() == pinned.size)
                            .and_then(|m| meta_modified(&m).ok())
                            .is_some_and(|d| d.as_secs() == e.mtime_secs)
                })
        })
}

async fn download_and_verify(
    file: &ModelFile,
    dest: &Path,
    label: &str,
    notify: Notify<'_>,
) -> crate::host::Result<()> {
    let mut part_name = dest.as_os_str().to_os_string();
    part_name.push(".part");
    let part = PathBuf::from(part_name);
    let existing = fs::metadata(&part).map_or(0, |m| m.len());
    let resume_from = if existing > file.size {
        let _ = fs::remove_file(&part);
        0
    } else {
        existing
    };
    if resume_from < file.size {
        notify(&format!(
            "offline: downloading {label} ({})…",
            format_bytes(file.size)
        ))?;
        let mut req = nanocode_http::client()
            .get(file.url)
            .header(ACCEPT_ENCODING, "identity");
        if resume_from > 0 {
            req = req.header(RANGE, format!("bytes={resume_from}-"));
        }
        let mut resp = req.send().await.map_err(|e| {
            format!(
                "offline: failed to download {label}: {}",
                nanocode_http::error_detail(&e)
            )
        })?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("offline: download of {label} returned HTTP {status}").into());
        }
        let appending = resume_from > 0 && status == StatusCode::PARTIAL_CONTENT;
        let start_offset = if appending { resume_from } else { 0 };
        let wanted = file.size - start_offset;
        if let Some(offered) = resp.content_length()
            && offered != wanted
        {
            return Err(format!(
                "offline: download of {label} offered {offered} bytes instead of {wanted};                  something between this machine and the model host answered for it"
            )
            .into());
        }
        let mut opts = OpenOptions::new();
        opts.create(true);
        if appending {
            opts.append(true);
        } else {
            opts.write(true).truncate(true);
        }
        let mut writer = BufWriter::with_capacity(
            256 * 1024,
            opts.open(&part).path_err("failed to open", &part)?,
        );
        let (mut written, started, mut last_report) =
            (start_offset, Instant::now(), Instant::now());
        while let Some(chunk) = resp.chunk().await.map_err(|e| {
            format!(
                "offline: interrupted downloading {label}: {}",
                nanocode_http::error_detail(&e)
            )
        })? {
            writer
                .write_all(&chunk)
                .path_err("write failed for", &part)?;
            written = written.saturating_add(chunk.len() as u64);
            if written > file.size {
                remove(&part)?;
                return Err(format!(
                    "offline: download of {label} ran past its {} bytes",
                    file.size
                )
                .into());
            }
            if last_report.elapsed() >= Duration::from_millis(PROGRESS_INTERVAL_MS) {
                notify(&format_progress(
                    label,
                    written,
                    file.size,
                    start_offset,
                    started.elapsed(),
                ))?;
                last_report = Instant::now();
            }
        }
        writer.flush().path_err("flush failed for", &part)?;
        if written != file.size {
            return Err(format!(
                "offline: incomplete {label}: got {written}/{} bytes (re-run to resume)",
                file.size
            )
            .into());
        }
        notify(&format!(
            "offline: downloaded {label} ({})",
            format_bytes(file.size)
        ))?;
    }
    let digest = hash_file_async(&part, file.size, label, notify).await?;
    if digest != file.sha256 {
        let _ = fs::remove_file(&part);
        return Err(format!(
            "offline: integrity check failed for {label}: expected {}, got {digest}",
            file.sha256
        )
        .into());
    }
    fs::rename(&part, dest).path_err("failed to move", dest)?;
    Ok(())
}

async fn hash_file_async(
    path: &Path,
    expected_size: u64,
    label: &str,
    notify: Notify<'_>,
) -> crate::host::Result<String> {
    let (path, label) = (path.to_path_buf(), label.to_owned());
    let (tx, mut rx) = nanocode_sync::mpsc::channel(32);
    std::thread::Builder::new()
        .name("nanocode-offline-hash".to_owned())
        .spawn(move || {
            let res: Res<String> = (|| {
                let file = File::open(&path).path_err("cannot open", &path)?;
                let mut reader = BufReader::with_capacity(HASH_BUFFER_BYTES, file);
                let mut buf = vec![0u8; HASH_BUFFER_BYTES];
                let (mut hasher, mut done, mut last) = (Sha256::default(), 0u64, Instant::now());
                loop {
                    let n = reader.read(&mut buf).path_err("read failed for", &path)?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                    done = done.saturating_add(n as u64);
                    if expected_size >= 64 * 1024 * 1024
                        && last.elapsed() >= Duration::from_millis(PROGRESS_INTERVAL_MS)
                    {
                        let pct = percent_of(done, expected_size);
                        let _ =
                            tx.blocking_send(Err(format!("offline: verifying {label} · {pct}%")));
                        last = Instant::now();
                    }
                }
                reader
                    .into_inner()
                    .sync_all()
                    .path_err("cannot sync", &path)?;
                let mut out = String::with_capacity(64);
                for b in hasher.finalize() {
                    let _ = write!(out, "{b:02x}");
                }
                Ok(out)
            })();
            let _ = tx.blocking_send(Ok(res));
        })
        .off("failed to spawn verifier thread")?;
    while let Some(event) = rx.recv().await {
        match event {
            Err(msg) => notify(&msg)?,
            Ok(result) => return result.map_err(Into::into),
        }
    }
    Err("offline: verifier thread ended without a result".into())
}

async fn acquire_exclusive_lock(
    path: &Path,
    wait_message: &str,
    notify: Notify<'_>,
) -> crate::host::Result<File> {
    let file = open_lock_file(path)?;
    match file.try_lock() {
        Ok(()) => return Ok(file),
        Err(TryLockError::WouldBlock) => notify(wait_message)?,
        Err(TryLockError::Error(e)) => {
            return Err(Err::<(), _>(e)
                .path_err("failed to lock", path)
                .unwrap_err()
                .into());
        }
    }
    let path_owned = path.to_path_buf();
    on_worker("nanocode-offline-lock", move || {
        file.lock()
            .map(|()| file)
            .path_err("failed to lock", &path_owned)
    })
    .await
}

fn open_lock_file(path: &Path) -> Res<File> {
    OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .path_err("failed to open", path)
}

fn acquire_lease(leases_dir: &Path) -> Res<LeaseGuard> {
    let path = leases_dir.join(format!(
        "{}-{}.lease",
        std::process::id(),
        nanocode::platform::uuid_v7()
    ));
    let unlocked = path.with_extension("new");
    let file = open_lock_file(&unlocked)?;
    file.lock()
        .and_then(|()| fs::rename(&unlocked, &path))
        .path_err("failed to lock lease", &path)?;
    Ok(LeaseGuard { path, file })
}

async fn ensure_server(
    launch: &Launch,
    notify: Notify<'_>,
) -> crate::host::Result<((u16, Option<u64>), LeaseGuard)> {
    let run = &launch.run;
    let _starting = acquire_exclusive_lock(
        &run.file(SERVER_LOCK),
        "offline: waiting for another nanocode instance to start the local engine…",
        notify,
    )
    .await?;
    let leases_dir = run.file(LEASES_DIR);
    let shared = count_active_leases(&leases_dir).path_err("cannot read", &leases_dir)? > 0;
    let found = find_server(run).await?;
    let lease = acquire_lease(&leases_dir)?;
    if let Some(ready) = join_server(launch, &found, shared, notify).await? {
        return Ok((ready, lease));
    }
    let port = run.record().map(|r| r.port);
    stop_server(run, found).await?;
    Ok((start_server(launch, port, notify).await?, lease))
}

async fn find_server(run: &RunDir) -> crate::host::Result<Found> {
    let deadline = Instant::now() + Duration::from_secs(TERM_TIMEOUT_SECS);
    while !run.lock_free(ENGINE_LOCK)? {
        if let Some(record) = run.supervised_record() {
            return Ok(if run.lock_free(SUPERVISOR_LOCK)? {
                Found::Orphaned(record)
            } else {
                Found::Supervised(record)
            });
        }
        if Instant::now() >= deadline {
            let lock = run.file(ENGINE_LOCK);
            return Err(format!(
                "offline: a running engine holds {0} but left no record;                  find it with `lsof {0}` and stop it",
                lock.display()
            )
            .into());
        }
        sleep(Duration::from_millis(READY_POLL_MS)).await;
    }
    let Some(record) = run.record().filter(|r| r.engine.is_none()) else {
        return Ok(Found::Stopped);
    };
    let pid = fs::read_to_string(run.file(ENGINE_PID_FILE))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .or(record.engine_pid);
    Ok(
        match pid
            .and_then(|p| {
                engine_parent(p, record.port)
                    .transpose()
                    .map(|r| r.map(|pp| (p, pp)))
            })
            .transpose()?
        {
            Some((pid, parent)) => {
                let supervised = parent == record.supervisor_pid;
                Found::Unlocked(record, pid, supervised)
            }
            None => Found::Stopped,
        },
    )
}

async fn join_server(
    launch: &Launch,
    found: &Found,
    shared: bool,
    notify: Notify<'_>,
) -> crate::host::Result<Option<(u16, Option<u64>)>> {
    let (record, supervised) = match found {
        Found::Stopped | Found::Orphaned(_) => return Ok(None),
        Found::Supervised(r) => (r, true),
        Found::Unlocked(r, _, s) => (r, *s),
    };
    let wanted = EngineStamp::of(&launch.server_bin, &launch.metallib)?;
    if !(supervised && record.runs(&wanted)) {
        if !shared {
            return Ok(None);
        }
        notify("offline: joining the running engine, which other sessions still use…")?;
    }
    if matches!(found, Found::Unlocked(..)) {
        return Ok(probe_ready_model(record.port)
            .await
            .map(|cw| (record.port, cw)));
    }
    match wait_for_ready(&launch.run, notify).await? {
        Waited::Ready(port, cw) => Ok(Some((port, cw))),
        Waited::TimedOut if shared => Err(not_ready(&launch.run)),
        Waited::Stopped | Waited::TimedOut => Ok(None),
    }
}

async fn start_server(
    launch: &Launch,
    previous_port: Option<u16>,
    notify: Notify<'_>,
) -> crate::host::Result<(u16, Option<u64>)> {
    let run = &launch.run;
    let lock_path = run.file(ENGINE_LOCK);
    let deadline = Instant::now() + Duration::from_secs(KILL_TIMEOUT_SECS);
    let lock = loop {
        if let Some(lock) = claim(&lock_path)? {
            break lock;
        }
        if Instant::now() >= deadline {
            return Err(format!("offline: {} is still held", lock_path.display()).into());
        }
        sleep(Duration::from_millis(READY_POLL_MS)).await;
    };
    let port = usable_port(previous_port)?;
    let log_path = run.file(ENGINE_LOG);
    if log_path.exists() {
        fs::rename(&log_path, run.file(ENGINE_LOG_PREVIOUS))
            .path_err("failed to move", &log_path)?;
    }
    for stale in [SERVER_FILE, ENGINE_PID_FILE] {
        remove(&run.file(stale))?;
    }
    notify("offline: starting local Qwen4-35B-A3B engine…")?;
    let supervisor_pid = spawn_supervisor(launch, port, lock)?;
    match wait_for_ready(run, notify).await? {
        Waited::Ready(port, cw) => Ok((port, cw)),
        Waited::Stopped => Err(format!(
            "offline: local engine exited before becoming ready:\n{}",
            run.log_tail()
        )
        .into()),
        Waited::TimedOut => {
            let error = not_ready(run);
            let run = run.clone();
            on_worker("nanocode-offline-stop", move || {
                stop_group(&run, supervisor_pid)
            })
            .await?;
            Err(error)
        }
    }
}

fn not_ready(run: &RunDir) -> crate::host::Error {
    format!(
        "offline: local engine did not become ready within {READY_TIMEOUT_SECS}s:\n{}",
        run.log_tail()
    )
    .into()
}

fn spawn_supervisor(launch: &Launch, port: u16, lock: File) -> Res<u32> {
    let exe = std::env::current_exe().off("cannot locate nanocode binary")?;
    let mut cmd = Command::new(exe);
    cmd.envs([
        (ENV_SUPERVISOR, OsString::from("1")),
        (ENV_SUP_PORT, port.to_string().into()),
        (ENV_SUP_ROOT, launch.root.as_os_str().to_os_string()),
        (
            ENV_SUP_SERVER_BIN,
            launch.server_bin.as_os_str().to_os_string(),
        ),
        (ENV_SUP_METALLIB, launch.metallib.as_os_str().to_os_string()),
        (
            ENV_SUP_MODEL_DIR,
            launch.model_dir.as_os_str().to_os_string(),
        ),
        (
            ENV_SUP_GRACE,
            env_duration(&["NANOCODE_OFFLINE_GRACE_SECS"], 0)
                .to_string()
                .into(),
        ),
        (
            ENV_SUP_IDLE_SECS,
            env_duration(
                &[
                    "NANOCODE_OFFLINE_IDLE_RELEASE_SECS",
                    "NANOCODE_OFFLINE_IDLE_RELEASE",
                ],
                DEFAULT_IDLE_RELEASE_SECS,
            )
            .to_string()
            .into(),
        ),
        (
            ENV_SUP_CONCURRENT,
            env_parse("NANOCODE_OFFLINE_MAX_CONCURRENT", DEFAULT_MAX_CONCURRENT)
                .to_string()
                .into(),
        ),
        (
            ENV_SUP_ANE,
            env_on_off("NANOCODE_OFFLINE_ANE", "off").into(),
        ),
        (
            ENV_SUP_DFLASH,
            env_on_off("NANOCODE_OFFLINE_DFLASH", "on").into(),
        ),
        (
            ENV_SUP_LOG_BYTES,
            env_parse("NANOCODE_OFFLINE_LOG_BYTES", DEFAULT_LOG_BYTES)
                .to_string()
                .into(),
        ),
    ])
    .current_dir(&launch.root)
    .stdin(Stdio::from(lock))
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    lead_group(&mut cmd);
    cmd.spawn()
        .map(|c| c.id())
        .off("failed to spawn supervisor")
}

#[cfg(unix)]
fn lead_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

#[cfg(not(unix))]
fn lead_group(_cmd: &mut Command) {}

async fn wait_for_ready(run: &RunDir, notify: Notify<'_>) -> crate::host::Result<Waited> {
    let log_path = run.file(ENGINE_LOG);
    let deadline = Instant::now() + Duration::from_secs(READY_TIMEOUT_SECS);
    let mut last_line = String::new();
    while Instant::now() < deadline {
        let record = run.supervised_record();
        if let Some(r) = &record
            && let Some(cw) = probe_ready_model(r.port).await
        {
            return Ok(Waited::Ready(r.port, cw));
        }
        if run.lock_free(ENGINE_LOCK)? || record.is_some() && run.lock_free(SUPERVISOR_LOCK)? {
            return Ok(Waited::Stopped);
        }
        if let Some(line) = read_tail(&log_path).ok().and_then(|s| {
            s.lines()
                .rev()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(str::to_owned)
        }) && line != last_line
        {
            notify(&format!("offline: {line}"))?;
            last_line = line;
        }
        sleep(Duration::from_millis(READY_POLL_MS)).await;
    }
    Ok(Waited::TimedOut)
}

async fn probe_json<T: DeserializeOwned>(port: u16, path: &str) -> Option<T> {
    let resp = nanocode_http::client()
        .get(format!("http://127.0.0.1:{port}{path}"))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .ok()?;
    resp.status().is_success().then_some(())?;
    resp.json().await.ok()
}

async fn probe_ready_model(port: u16) -> Option<Option<u64>> {
    #[derive(Deserialize)]
    struct ReadyResponse {
        ready: bool,
    }
    #[derive(Deserialize)]
    struct ModelsResponse {
        data: Vec<ModelEntry>,
    }
    #[derive(Deserialize)]
    struct ModelEntry {
        id: String,
        context_window: Option<u64>,
        context_length: Option<u64>,
        max_model_len: Option<u64>,
    }

    probe_json::<ReadyResponse>(port, "/ready")
        .await?
        .ready
        .then_some(())?;
    let listed: ModelsResponse = probe_json(port, "/v1/models").await?;
    let e = listed.data.iter().find(|e| e.id == MODEL_ID)?;
    Some(e.context_window.or(e.context_length).or(e.max_model_len))
}

pub(crate) fn supervise_if_requested() -> Option<ExitCode> {
    let outcome = if let Ok(group) = std::env::var(ENV_GUARD) {
        run_guard(&group)
    } else if std::env::var_os(ENV_SUPERVISOR).as_deref() == Some(OsStr::new("1")) {
        run_supervisor()
    } else {
        return None;
    };
    Some(if outcome.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

struct SupervisorConfig {
    port: u16,
    root: PathBuf,
    server_bin: PathBuf,
    metallib: PathBuf,
    model_dir: PathBuf,
    grace: Option<Duration>,
    idle_release_secs: u64,
    max_concurrent: u32,
    ane: String,
    dflash: String,
    log_bytes_max: u64,
}

impl SupervisorConfig {
    fn from_env() -> Res<Self> {
        let grace_secs = env_parse(ENV_SUP_GRACE, 0u64);
        Ok(Self {
            port: env_req(ENV_SUP_PORT)?
                .parse()
                .map_err(|e: std::num::ParseIntError| e.to_string())?,
            root: PathBuf::from(env_req(ENV_SUP_ROOT)?),
            server_bin: PathBuf::from(env_req(ENV_SUP_SERVER_BIN)?),
            metallib: PathBuf::from(env_req(ENV_SUP_METALLIB)?),
            model_dir: PathBuf::from(env_req(ENV_SUP_MODEL_DIR)?),
            grace: (grace_secs > 0).then(|| Duration::from_secs(grace_secs)),
            idle_release_secs: env_parse(ENV_SUP_IDLE_SECS, DEFAULT_IDLE_RELEASE_SECS),
            max_concurrent: env_parse(ENV_SUP_CONCURRENT, DEFAULT_MAX_CONCURRENT),
            ane: env_on_off(ENV_SUP_ANE, "off"),
            dflash: env_on_off(ENV_SUP_DFLASH, "on"),
            log_bytes_max: env_parse(ENV_SUP_LOG_BYTES, DEFAULT_LOG_BYTES),
        })
    }
}

fn run_supervisor() -> Res<()> {
    let config = SupervisorConfig::from_env()?;
    let run = RunDir::of(&config.root);
    let supervising = open_lock_file(&run.file(SUPERVISOR_LOCK))?;
    supervising
        .lock()
        .off(&format!("cannot lock {SUPERVISOR_LOCK}"))?;
    let outcome = supervise(&config, &run);
    if let Err(error) = &outcome {
        append_log(&run, error);
    }
    outcome.and(remove(&run.file(SERVER_FILE)))
}

fn supervise(config: &SupervisorConfig, run: &RunDir) -> Res<()> {
    let mut guard = spawn_guard()?;
    let mut port = config.port;
    let mut engine = launch_engine(config, run, port);
    let (mut idle_since, mut restarts) = (None::<Instant>, Vec::<Instant>::new());
    loop {
        std::thread::sleep(Duration::from_secs(1));
        bound_log(run, config.log_bytes_max);
        if matches!(guard.try_wait(), Ok(Some(_))) {
            match spawn_guard() {
                Ok(spawned) => guard = spawned,
                Err(error) => append_log(run, &error),
            }
        }
        let unused = matches!(count_active_leases(&run.file(LEASES_DIR)), Ok(0));
        let running = engine
            .as_mut()
            .and_then(|c| (!matches!(c.try_wait(), Ok(Some(_)))).then_some(c));
        let Some(child) = running else {
            if unused {
                return Ok(());
            }
            let now = Instant::now();
            restarts.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
            if restarts.len() >= 5 {
                return Err("offline: local engine exited repeatedly".to_owned());
            }
            restarts.push(now);
            port = usable_port(Some(port))?;
            engine = launch_engine(config, run, port);
            continue;
        };
        let Some(grace) = config.grace.filter(|_| unused) else {
            idle_since = None;
            continue;
        };
        if idle_since.get_or_insert_with(Instant::now).elapsed() < grace {
            continue;
        }
        if let Ok(Some(_)) = claim(&run.file(SERVER_LOCK))
            && matches!(count_active_leases(&run.file(LEASES_DIR)), Ok(0))
            && stop_child(child).is_ok()
        {
            return Ok(());
        }
        idle_since = None;
    }
}

fn spawn_guard() -> Res<Child> {
    let exe = std::env::current_exe().off("cannot locate nanocode binary")?;
    let mut cmd = Command::new(exe);
    cmd.env_remove(ENV_SUPERVISOR)
        .env(ENV_GUARD, std::process::id().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    lead_group(&mut cmd);
    cmd.spawn().off("failed to spawn the engine guard")
}

fn run_guard(group: &str) -> Res<()> {
    let group: u32 = group.parse().off(ENV_GUARD)?;
    let root = env_req(ENV_SUP_ROOT)?;
    std::io::copy(&mut std::io::stdin(), &mut std::io::sink())
        .off("the engine guard lost its supervisor")?;
    let run = RunDir::of(Path::new(&root));
    if !run
        .supervised_record()
        .is_some_and(|r| r.supervisor_pid == group)
        || run.lock_free(ENGINE_LOCK)?
    {
        return Ok(());
    }
    append_log(&run, "offline: the supervisor died; stopping its engine");
    stop_group(&run, group)
}

fn append_log(run: &RunDir, message: &str) {
    let _ = OpenOptions::new()
        .create(true)
        .append(true)
        .open(run.file(ENGINE_LOG))
        .and_then(|mut log| writeln!(log, "{message}"));
}

fn bound_log(run: &RunDir, bytes_max: u64) {
    let log_path = run.file(ENGINE_LOG);
    if fs::metadata(&log_path).map_or(0, |m| m.len()) <= bytes_max {
        return;
    }
    let kept = fs::copy(&log_path, run.file(ENGINE_LOG_PREVIOUS)).map(drop);
    let emptied = OpenOptions::new()
        .write(true)
        .open(&log_path)
        .and_then(|log| log.set_len(0));
    if let Err(e) = kept.and(emptied) {
        append_log(run, &format!("offline: cannot rotate the engine log: {e}"));
    }
}

fn launch_engine(config: &SupervisorConfig, run: &RunDir, port: u16) -> Option<Child> {
    let server_path = run.file(SERVER_FILE);
    let launched = EngineStamp::of(&config.server_bin, &config.metallib)
        .map(|engine| ServerRecord::supervised(port, engine))
        .and_then(|r| {
            write_json(
                &server_path,
                &server_path.with_extension("json.tmp"),
                &r,
                "server record",
            )
        })
        .and_then(|()| {
            let log_path = run.file(ENGINE_LOG);
            let stdout = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&log_path)
                .path_err("cannot open", &log_path)?;
            let stderr = stdout.try_clone().off("cannot clone log handle")?;
            let prefix_cache_dir = config.root.join("cache").join("prefix");
            let _ = fs::create_dir_all(&prefix_cache_dir);
            let mut cmd = Command::new(&config.server_bin);
            for (flag, val) in [
                ("--host", OsString::from("127.0.0.1")),
                ("--port", port.to_string().into()),
                ("--model-dir", config.model_dir.as_os_str().to_os_string()),
                ("--metallib", config.metallib.as_os_str().to_os_string()),
                (
                    "--prefix-cache-dir",
                    prefix_cache_dir.as_os_str().to_os_string(),
                ),
                ("--max-concurrent", config.max_concurrent.to_string().into()),
                (
                    "--idle-release-secs",
                    config.idle_release_secs.to_string().into(),
                ),
                ("--ane", OsString::from(&config.ane)),
                ("--dflash", OsString::from(&config.dflash)),
            ] {
                cmd.arg(flag).arg(val);
            }
            cmd.stdin(Stdio::inherit())
                .stdout(Stdio::from(stdout))
                .stderr(Stdio::from(stderr))
                .spawn()
                .off(&format!("failed to launch {SERVER_BIN_NAME}"))
        });
    match launched {
        Ok(child) => Some(child),
        Err(error) => {
            append_log(run, &error);
            None
        }
    }
}

fn count_active_leases(leases_dir: &Path) -> std::io::Result<u32> {
    let mut active = 0u32;
    for entry in fs::read_dir(leases_dir)? {
        let path = entry?.path();
        if path.extension().and_then(OsStr::to_str) != Some("lease") {
            continue;
        }
        let file = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        match file.try_lock() {
            Ok(()) => drop(fs::remove_file(&path)),
            Err(TryLockError::WouldBlock) => active = active.saturating_add(1),
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
    Ok(active)
}

fn claim(path: &Path) -> Res<Option<File>> {
    let file = open_lock_file(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e).path_err("failed to lock", path),
    }
}

fn remove(path: &Path) -> Res<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e).path_err("failed to remove", path),
        _ => Ok(()),
    }
}

fn send_signal(is_group: bool, target: u32, kill: bool) {
    #[cfg(unix)]
    if let Ok(id) = i32::try_from(target) {
        let sig = if kill {
            nanocode_sys::libc::SIGKILL
        } else {
            nanocode_sys::libc::SIGTERM
        };
        let _ = if is_group {
            nanocode_sys::unix::signal_group(id, sig)
        } else {
            nanocode_sys::unix::signal_process(id, sig)
        };
    }
    #[cfg(not(unix))]
    let _ = (is_group, target, kill);
}

fn stop(what: &str, signal: impl Fn(bool), mut stopped: impl FnMut() -> Res<bool>) -> Res<()> {
    for (kill, secs) in [(false, TERM_TIMEOUT_SECS), (true, KILL_TIMEOUT_SECS)] {
        if stopped()? {
            return Ok(());
        }
        signal(kill);
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if stopped()? {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Err(format!("offline: {what} did not stop"))
}

fn stop_group(run: &RunDir, group: u32) -> Res<()> {
    stop(
        &format!("the local engine in process group {group}"),
        |kill| send_signal(true, group, kill),
        || run.lock_free(ENGINE_LOCK),
    )
}

fn stop_child(child: &mut Child) -> Res<()> {
    let pid = child.id();
    stop(
        "the local engine",
        |kill| send_signal(false, pid, kill),
        || {
            child
                .try_wait()
                .map(|s| s.is_some())
                .map_err(|e| e.to_string())
        },
    )
}

async fn stop_server(run: &RunDir, found: Found) -> crate::host::Result<()> {
    let run = run.clone();
    on_worker("nanocode-offline-stop", move || match found {
        Found::Stopped => Ok(()),
        Found::Supervised(r) | Found::Orphaned(r) => stop_group(&run, r.supervisor_pid),
        Found::Unlocked(r, pid, supervised) => stop(
            &format!("the local engine {pid}"),
            |kill| {
                if supervised {
                    send_signal(false, r.supervisor_pid, kill);
                }
                send_signal(false, pid, kill);
            },
            || Ok(engine_parent(pid, r.port)?.is_none()),
        ),
    })
    .await
}

fn engine_parent(pid: u32, port: u16) -> Res<Option<u32>> {
    let output = Command::new("ps")
        .args(["-ww", "-o", "ppid=,command=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .output()
        .off(&format!("cannot inspect process {pid}"))?;
    let listed = String::from_utf8_lossy(&output.stdout);
    let Some((parent, command)) = listed.trim().split_once(' ') else {
        return Ok(None);
    };
    if !command.contains(&format!("--port {port} --model-dir")) {
        return Ok(None);
    }
    parent
        .parse()
        .map(Some)
        .off(&format!("cannot read the parent of process {pid}"))
}

async fn on_worker<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> Res<T> + Send + 'static,
) -> crate::host::Result<T> {
    let (tx, mut rx) = nanocode_sync::mpsc::channel(1);
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || drop(tx.blocking_send(work())))
        .off("failed to spawn a worker thread")?;
    rx.recv()
        .await
        .ok_or_else(|| "offline: a worker thread ended without a result".to_owned())?
        .map_err(Into::into)
}

fn write_json<T: Serialize>(path: &Path, tmp: &Path, value: &T, what: &str) -> Res<()> {
    let bytes = serde_json::to_vec_pretty(value).off(&format!("failed to encode {what}"))?;
    fs::write(tmp, bytes).path_err("failed to write", tmp)?;
    fs::rename(tmp, path).path_err("failed to rename", path)
}

fn usable_port(preferred: Option<u16>) -> Res<u16> {
    if let Some(port) = preferred.filter(|p| *p != 0)
        && TcpListener::bind(("127.0.0.1", port)).is_ok()
    {
        return Ok(port);
    }
    TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .off("cannot allocate local port")
}

fn meta_modified(meta: &fs::Metadata) -> Res<Duration> {
    Ok(meta
        .modified()
        .off("cannot read mtime")?
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default())
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn env_req(name: &str) -> Res<String> {
    std::env::var(name).map_err(|e| e.to_string())
}

fn env_parse<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

fn env_duration(names: &[&str], default: u64) -> u64 {
    names
        .iter()
        .find_map(|n| std::env::var(n).ok().and_then(|v| parse_duration_secs(&v)))
        .unwrap_or(default)
}

fn parse_duration_secs(raw: &str) -> Option<u64> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if ["off", "none", "never", "forever"]
        .iter()
        .any(|s| t.eq_ignore_ascii_case(s))
    {
        return Some(0);
    }
    if let Ok(secs) = t.parse::<u64>() {
        return Some(secs);
    }
    for (suffix, mult) in [('s', 1u64), ('m', 60), ('h', 3600)] {
        if let Some(prefix) = t.strip_suffix(suffix) {
            return prefix
                .trim()
                .parse::<u64>()
                .ok()
                .map(|n| n.saturating_mul(mult));
        }
    }
    None
}

fn env_on_off(name: &str, default: &str) -> String {
    let Some(t) = env_nonempty(name) else {
        return default.to_owned();
    };
    if ["on", "true", "yes", "1"]
        .iter()
        .any(|s| t.eq_ignore_ascii_case(s))
    {
        "on".to_owned()
    } else if ["off", "false", "no", "0"]
        .iter()
        .any(|s| t.eq_ignore_ascii_case(s))
    {
        "off".to_owned()
    } else {
        default.to_owned()
    }
}

fn percent_of(done: u64, total: u64) -> u64 {
    if total == 0 {
        return 100;
    }
    u64::try_from(u128::from(done).saturating_mul(100) / u128::from(total)).unwrap_or(100)
}

fn format_bytes(bytes: u64) -> String {
    const GIB: u128 = 1024 * 1024 * 1024;
    const MIB: u128 = 1024 * 1024;
    let count = u128::from(bytes);
    if count >= GIB {
        let s = (count.saturating_mul(100) + GIB / 2) / GIB;
        format!("{}.{:02} GiB", s / 100, s % 100)
    } else if count >= MIB {
        let s = (count.saturating_mul(10) + MIB / 2) / MIB;
        format!("{}.{} MiB", s / 10, s % 10)
    } else {
        format!("{bytes} B")
    }
}

fn format_progress(
    label: &str,
    done: u64,
    total: u64,
    start_offset: u64,
    elapsed: Duration,
) -> String {
    let pct = percent_of(done, total);
    let mut out = format!(
        "offline: downloading {label} · {} / {} ({pct}%)",
        format_bytes(done),
        format_bytes(total)
    );
    let elapsed_ms = elapsed.as_millis();
    let delta = u128::from(done.saturating_sub(start_offset));
    if elapsed_ms > 250 && delta > 0 {
        let bps = delta.saturating_mul(1_000) / elapsed_ms;
        let mb_tenths = delta.saturating_mul(10_000) / elapsed_ms.saturating_mul(1024 * 1024);
        let eta = u128::from(total.saturating_sub(done))
            .saturating_add(bps / 2)
            .checked_div(bps)
            .unwrap_or(0);
        let _ = write!(
            out,
            " · {}.{} MB/s · ETA {eta}s",
            mb_tenths / 10,
            mb_tenths % 10
        );
    }
    out
}

fn read_tail(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let bytes = file.metadata()?.len();
    file.seek(SeekFrom::Start(bytes.saturating_sub(LOG_TAIL_BYTES)))?;
    let mut tail = Vec::new();
    file.take(LOG_TAIL_BYTES).read_to_end(&mut tail)?;
    Ok(String::from_utf8_lossy(&tail).into_owned())
}
