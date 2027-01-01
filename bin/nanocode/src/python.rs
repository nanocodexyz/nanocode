use nanocode_compression::xz::{Action, Status, Stream};
use psh_engine::util::{BlockingOptions, LocalBoxFuture, Mode, SyncCtx, UtilCtx, UtilEntry};
#[cfg(unix)]
use std::os::unix::{
    ffi::OsStrExt,
    fs::PermissionsExt,
    process::{CommandExt, ExitStatusExt},
};
use std::{
    ffi::OsString,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};
pub const UTILITY: UtilEntry = UtilEntry {
    names: &["python3", "python"],
    mode: Mode::SandboxOnly,
    destructive: false,
    run: utility,
};
const PROGRAM: &str = "nanocode-python";
const DIGEST: Option<&str> = option_env!("NANOCODE_PYTHON_SHA256");
const RELEASE: &str = "https://github.com/nanocodexyz/nanocode/releases/download/nanocode-cli";
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
const CANCEL_POLL: Duration = Duration::from_millis(20);
const UNPACK_CHUNK: usize = 1 << 20;
const PIPE_CAPACITY: usize = 1 << 16;
fn utility<'a>(ctx: &'a mut UtilCtx<'_>, argv: &'a [Vec<u8>]) -> LocalBoxFuture<'a, i32> {
    Box::pin(ctx.run_blocking(BlockingOptions { stdin: true }, argv.to_vec(), body))
}
fn body(ctx: &mut SyncCtx, argv: Vec<Vec<u8>>) -> i32 {
    ctx.no_replay();
    let Some(native) = ctx.files().native() else {
        ctx.error("needs the machine's own files");
        return 1;
    };
    let program = match program() {
        Ok(p) => p,
        Err(e) => {
            ctx.error(&e);
            return 1;
        }
    };
    let cwd = match native(ctx.cwd()) {
        Ok(c) => c,
        Err(e) => {
            ctx.error(&format!("cannot start: {e}"));
            return 1;
        }
    };
    let mut cmd = Command::new(&program);
    if let Some((name, args)) = argv.split_first() {
        #[cfg(unix)]
        cmd.arg0(os(name));
        let _ = name;
        cmd.args(args.iter().map(|a| os(a)));
    }
    cmd.env_clear()
        .envs(ctx.env().iter().map(|(k, v)| (os(k), os(v))))
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            ctx.error(&format!("cannot start {}: {e}", program.display()));
            return 1;
        }
    };
    let stdout = forward(child.stdout.take(), ctx.writer(1));
    let stderr = forward(child.stderr.take(), ctx.writer(2));
    let stop = ctx.canceller();
    let status = if feed(ctx, &mut child, &*stop) {
        None
    } else {
        wait(&mut child, &*stop)
    };
    let Some(status) = status else {
        drop(child.kill());
        drop(child.wait());
        return 128 + psh_engine::host::SIGTERM;
    };
    drop(stdout.join());
    drop(stderr.join());
    match status {
        Ok(s) => exit_code(s),
        Err(e) => {
            ctx.error(&format!("cannot wait for {}: {e}", program.display()));
            1
        }
    }
}
fn os(bytes: &[u8]) -> OsString {
    #[cfg(unix)]
    return std::ffi::OsStr::from_bytes(bytes).to_owned();
    #[cfg(not(unix))]
    String::from_utf8_lossy(bytes).into_owned().into()
}
fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    return status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or_default());
    #[cfg(not(unix))]
    status.code().unwrap_or(1)
}
fn executable(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    return fs::set_permissions(path, fs::Permissions::from_mode(0o755));
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}
fn forward(
    pipe: Option<impl Read + Send + 'static>,
    mut writer: psh_engine::util::SyncWriter,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let Some(mut pipe) = pipe else { return };
        let mut buf = vec![0; PIPE_CAPACITY];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => return,
                Ok(n) if writer.write_all(&buf[..n]).is_err() => return,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    })
}
fn feed(ctx: &mut SyncCtx, child: &mut Child, stop: &dyn Fn() -> bool) -> bool {
    let Some(mut pipe) = child.stdin.take() else {
        return false;
    };
    if !ctx.stdin_readable() {
        return false;
    }
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(1);
    thread::spawn(move || {
        while let Ok(chunk) = rx.recv() {
            if pipe.write_all(&chunk).is_err() {
                return;
            }
        }
    });
    let mut buf = vec![0; PIPE_CAPACITY];
    loop {
        if !matches!(child.try_wait(), Ok(None)) {
            return false;
        }
        let n = match ctx.stdin().read(&mut buf) {
            Ok(0) => return false,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted && stop() => return true,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                ctx.error(&format!("read error: {e}"));
                return false;
            }
        };
        let mut chunk = buf[..n].to_vec();
        loop {
            match tx.try_send(chunk) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Disconnected(_)) => return false,
                Err(mpsc::TrySendError::Full(back)) => chunk = back,
            }
            if stop() {
                return true;
            }
            if !matches!(child.try_wait(), Ok(None)) {
                return false;
            }
            thread::sleep(CANCEL_POLL);
        }
    }
}
fn wait(child: &mut Child, stop: &dyn Fn() -> bool) -> Option<std::io::Result<ExitStatus>> {
    loop {
        match child.try_wait() {
            Ok(Some(s)) => return Some(Ok(s)),
            Ok(None) => {}
            Err(e) => return Some(Err(e)),
        }
        if stop() {
            return None;
        }
        thread::sleep(CANCEL_POLL);
    }
}
fn program() -> Result<PathBuf, String> {
    let suffix = std::env::consts::EXE_SUFFIX;
    let Some(digest) = DIGEST else {
        let beside = std::env::current_exe()
            .map_err(|e| e.to_string())?
            .with_file_name(format!("{PROGRAM}{suffix}"));
        return beside
            .is_file()
            .then_some(beside)
            .ok_or_else(|| format!("this build of nanocode has no Python: build {PROGRAM} beside it (cargo build -p nanocode-python-cli)"));
    };
    let dir = nanocode_home::AgentHome::from_env()
        .map_err(|e| e.to_string())?
        .nanocode_home()
        .join("bin");
    let path = dir.join(format!("{PROGRAM}-{digest}{suffix}"));
    if path.is_file() {
        return Ok(path);
    }
    let release = std::env::var("NANOCODE_RELEASE").unwrap_or_else(|_| RELEASE.to_owned());
    let url = format!("{release}/{PROGRAM}-{digest}.xz");
    let bytes = fetch(&url, digest).map_err(|reason| {
        format!("Python is downloaded the first time a command runs it, and getting {url} failed: {reason}; connect to the network and run the command again")
    })?;
    let partial = dir.join(format!(".{PROGRAM}-{digest}.{}", std::process::id()));
    let installed = fs::create_dir_all(&dir)
        .and_then(|()| fs::write(&partial, &bytes))
        .and_then(|()| executable(&partial))
        .and_then(|()| fs::rename(&partial, &path));
    if let Err(e) = installed {
        drop(fs::remove_file(&partial));
        return Err(format!("cannot install Python at {}: {e}", path.display()));
    }
    Ok(path)
}
fn fetch(url: &str, digest: &str) -> Result<Vec<u8>, String> {
    let resp = nanocode_http::blocking::Client::builder()
        .timeout(DOWNLOAD_TIMEOUT)
        .build()
        .and_then(|c| c.get(url).send())
        .and_then(nanocode_http::blocking::Response::error_for_status)
        .and_then(nanocode_http::blocking::Response::bytes)
        .map_err(|e| e.to_string())?;
    let bytes = unpack(&resp).map_err(|e| format!("it is not an xz stream ({e:?})"))?;
    let found: String = nanocode_tempo::sha256(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if found == digest {
        Ok(bytes)
    } else {
        Err(format!(
            "its SHA-256 is {found}, not the {digest} this nanocode was built with"
        ))
    }
}
fn unpack(mut packed: &[u8]) -> Result<Vec<u8>, nanocode_compression::xz::Error> {
    let mut stream = Stream::stream_decoder(u64::MAX);
    let mut bytes = Vec::new();
    loop {
        bytes.reserve(UNPACK_CHUNK);
        let before = stream.total_in();
        let status = stream.process_vec(packed, &mut bytes, Action::Finish)?;
        let read = usize::try_from(stream.total_in() - before).unwrap_or(packed.len());
        packed = &packed[read.min(packed.len())..];
        if status == Status::StreamEnd {
            return Ok(bytes);
        }
    }
}
