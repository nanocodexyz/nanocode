use nanocode_executor::{
    UnixListener, UnixStream,
    fs::{self, DirBuilder},
    process::Command,
};
use nanocode_io::AsyncReadExt;
use nanocode_sync::future::{Either, select};
use std::{
    ffi::OsStr,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
};

pub const NAME: &str = "Nanocode Computer Use";
pub const IDENTIFIER: &str = "xyz.nanocode.cua";
pub const SERVE: &str = "mcp-socket";
pub const SHIPPED: &str = "nanocode-cua.app";
const EXECUTABLE: &str = "nanocode-cua-driver";

pub enum Signature {
    Release,
    AdHoc,
}

pub fn path() -> Result<PathBuf, String> {
    let home =
        std::env::var_os("HOME").ok_or("HOME is unset, so the computer use app has no place")?;
    Ok(PathBuf::from(home)
        .join("Applications")
        .join(format!("{NAME}.app")))
}

fn info_text() -> String {
    let version = env!("CARGO_PKG_VERSION");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleExecutable</key>
	<string>{EXECUTABLE}</string>
	<key>CFBundleIdentifier</key>
	<string>{IDENTIFIER}</string>
	<key>CFBundleName</key>
	<string>{NAME}</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>{version}</string>
	<key>CFBundleVersion</key>
	<string>{version}</string>
	<key>LSUIElement</key>
	<true/>
</dict>
</plist>
"#
    )
}

pub async fn installed() -> Result<Option<PathBuf>, String> {
    let app = path()?;
    match fs::read_to_string(app.join("Contents/Info.plist")).await {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", app.display())),
        Ok(text) if text == info_text() => Ok(Some(app)),
        Ok(_) => Err(format!(
            "{} is not this nanocode's ({}): run nc cua install",
            app.display(),
            env!("CARGO_PKG_VERSION")
        )),
    }
}

pub fn requirement() -> Result<String, String> {
    let team = option_env!("NANOCODE_APPLE_TEAM_ID")
        .filter(|t| !t.is_empty())
        .ok_or("this nanocode was built without NANOCODE_APPLE_TEAM_ID, so it accepts no release signature for the computer use app")?;
    Ok(format!(
        "anchor apple generic and identifier \"{IDENTIFIER}\" and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = \"{team}\""
    ))
}

async fn tool(program: &str, args: &[&OsStr]) -> Result<(), String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .await
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "{program} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

pub async fn verify(app: &Path) -> Result<(), String> {
    let info = fs::read_to_string(app.join("Contents/Info.plist"))
        .await
        .map_err(|e| format!("cannot read {}: {e}", app.display()))?;
    if info != info_text() {
        return Err(format!(
            "{} is not this nanocode's ({}) computer use app",
            app.display(),
            env!("CARGO_PKG_VERSION")
        ));
    }
    let req = format!("-R={}", requirement()?);
    tool(
        "/usr/bin/codesign",
        &[
            "--verify".as_ref(),
            "--strict".as_ref(),
            req.as_ref(),
            app.as_os_str(),
        ],
    )
    .await
    .map_err(|e| {
        format!(
            "{} does not carry nanocode's release signature: {e}",
            app.display()
        )
    })
}

pub async fn write(app: &Path, driver: &Path) -> Result<(), String> {
    let failed = |what: &str, e: std::io::Error| format!("cannot {what} {}: {e}", app.display());
    let executable = app.join("Contents/MacOS");
    fs::create_dir_all(&executable)
        .await
        .map_err(|e| failed("create", e))?;
    fs::write(app.join("Contents/Info.plist"), info_text())
        .await
        .map_err(|e| failed("write", e))?;
    fs::copy(driver, executable.join(EXECUTABLE))
        .await
        .map_err(|e| failed("copy the driver into", e))?;
    Ok(())
}

pub async fn install(driver: &Path) -> Result<(PathBuf, Signature), String> {
    let app = path()?;
    let failed = |what: &str, e: std::io::Error| format!("cannot {what} {}: {e}", app.display());
    let shipped = driver
        .parent()
        .ok_or_else(|| format!("{} has no directory", driver.display()))?
        .join(SHIPPED);
    let release = fs::try_exists(&shipped)
        .await
        .map_err(|e| format!("cannot read {}: {e}", shipped.display()))?;
    if release {
        verify(&shipped).await?;
    }
    match fs::read_to_string(app.join("Contents/Info.plist")).await {
        Ok(text) if text.contains(&format!("<string>{IDENTIFIER}</string>")) => {
            fs::remove_dir_all(&app)
                .await
                .map_err(|e| failed("replace", e))?;
        }
        Ok(_) => {
            return Err(format!(
                "{} is another app: move it away first",
                app.display()
            ));
        }
        Err(e)
            if e.kind() == ErrorKind::NotFound && !fs::try_exists(&app).await.unwrap_or(true) => {}
        Err(e) => return Err(failed("read", e)),
    }
    if release {
        if let Some(parent) = app.parent() {
            fs::create_dir_all(parent)
                .await
                .map_err(|e| failed("create the folder of", e))?;
        }
        tool("/usr/bin/ditto", &[shipped.as_os_str(), app.as_os_str()]).await?;
        verify(&app).await?;
        return Ok((app, Signature::Release));
    }
    write(&app, driver).await?;
    tool(
        "/usr/bin/codesign",
        &[
            "--force".as_ref(),
            "--sign".as_ref(),
            "-".as_ref(),
            "--identifier".as_ref(),
            IDENTIFIER.as_ref(),
            app.as_os_str(),
        ],
    )
    .await?;
    Ok((app, Signature::AdHoc))
}

pub async fn launch(app: &Path) -> Result<UnixStream, String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "nanocode-cua-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .await
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let connected = accept(app, &dir.join("driver.sock")).await;
    let removed = fs::remove_dir_all(&dir)
        .await
        .map_err(|e| format!("cannot remove {}: {e}", dir.display()));
    let stream = connected?;
    removed?;
    Ok(stream)
}

async fn accept(app: &Path, socket: &Path) -> Result<UnixStream, String> {
    let listener = UnixListener::bind(socket)
        .map_err(|e| format!("cannot listen on {}: {e}", socket.display()))?;
    let mut child = Command::new("/usr/bin/open")
        .args(["-n", "-g", "-W", "-a"])
        .arg(app)
        .arg("--args")
        .arg(SERVE)
        .arg(socket)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot open {}: {e}", app.display()))?;
    match select(Box::pin(listener.accept()), Box::pin(child.wait())).await {
        Either::Left((Ok((stream, _)), _)) => {
            drop(nanocode_platform::spawn_task(async move {
                let _ = child.wait().await;
            }));
            Ok(stream)
        }
        Either::Left((Err(e), _)) => Err(format!("{NAME} did not connect: {e}")),
        Either::Right((exited, _)) => {
            let mut stderr = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                let _ = pipe.read_to_string(&mut stderr).await;
            }
            Err(format!(
                "{} exited before it connected ({}): {}",
                app.display(),
                exited.map_or_else(|e| e.to_string(), |s| s.to_string()),
                stderr.trim()
            ))
        }
    }
}
