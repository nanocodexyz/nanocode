use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;

use nanocode_computer_repl::{browser, browser_socket};

use crate::{
    cli::{CuaArgs, CuaCommand},
    host::{self, Result},
};

fn selected(home: &Path, names: &[String]) -> Result<Vec<browser::Browser>> {
    if names.is_empty() {
        return Ok(browser::browsers(home));
    }
    Ok(names
        .iter()
        .map(|n| browser::browser(home, n))
        .collect::<std::io::Result<_>>()?)
}

#[cfg(target_os = "macos")]
fn embedded_driver() -> Result<PathBuf> {
    Ok(nanocode_computer_repl::embedded_driver().ok_or_else(|| {
        let exe = std::env::current_exe().map_or_else(|_| String::new(), |p| p.display().to_string());
        format!("the built-in cua-driver, nanocode-cua-driver, is missing beside {exe}; reinstall nanocode")
    })?)
}

#[cfg(target_os = "macos")]
fn run(cmd: &mut Command) -> Result<()> {
    let status = cmd.status()?;
    status
        .success()
        .then_some(())
        .ok_or_else(|| format!("{cmd:?} failed ({status})").into())
}

pub async fn cua(args: CuaArgs) -> Result<()> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("HOME is not set")?;
    let state = host::home_dir(None)?.join("browser");
    match args.command {
        CuaCommand::Install {
            browser: names,
            skip_driver,
        } => {
            if !skip_driver {
                #[cfg(target_os = "macos")]
                {
                    let driver = embedded_driver()?;
                    run(Command::new(&driver).arg("install-app").arg(&driver))?;
                    run(Command::new(driver).arg("request-permissions"))?;
                }
                #[cfg(not(target_os = "macos"))]
                return Err(
                    "Native TURBO desktop control currently requires macOS ScreenCaptureKit."
                        .into(),
                );
            }
            let browsers = selected(&home, &names)?;
            if browsers.is_empty() {
                println!("No Chromium browser found; pass --browser NAME or a user data directory");
                return Ok(());
            }
            let ext = browser::install(
                &state,
                &std::env::current_exe()?,
                &["cua", "browser-host"],
                &browsers,
            )?;
            for b in &browsers {
                let st = if b.extension_loaded() {
                    "loaded"
                } else {
                    "not loaded yet"
                };
                println!(
                    "{}: native host {} — extension {st}",
                    b.name,
                    b.host_manifest().display()
                );
            }
            if browsers.iter().any(browser::Browser::extension_loaded) {
                println!("Reload the nanocode extension in chrome://extensions to apply updates.");
            }
            if browsers.iter().any(|b| !b.extension_loaded()) {
                println!(
                    "\nLoad the nanocode extension once in each browser: open chrome://extensions, turn on Developer mode, choose Load unpacked and pick\n  {}\nIts ID is {}.",
                    ext.display(),
                    browser::EXTENSION_ID
                );
            }
        }
        CuaCommand::Uninstall { browser: names } => {
            let removed = browser::uninstall(&state, &selected(&home, &names)?)?;
            let list = if removed.is_empty() {
                "no browser".to_owned()
            } else {
                removed.join(", ")
            };
            println!(
                "Removed the nanocode native host from {list}; remove the nanocode extension from chrome://extensions"
            );
        }
        CuaCommand::Status => {
            match nanocode_computer_repl::embedded_driver() {
                Some(path) => println!("cua-driver: {}", path.display()),
                None => println!("cua-driver: in-process macOS ScreenCaptureKit"),
            }
            #[cfg(target_os = "macos")]
            if let Ok(driver) = embedded_driver() {
                let _ = run(Command::new(driver).arg("permissions"));
            }
            for b in browser::browsers(&home) {
                let host = if b.host_manifest().is_file() {
                    "installed"
                } else {
                    "missing"
                };
                let ext = if b.extension_loaded() {
                    "loaded"
                } else {
                    "not loaded"
                };
                println!("{}: native host {host}, extension {ext}", b.name);
            }
            let socket = browser_socket(&home);
            println!("browser hosts: {}", browser::host_dir(&socket).display());
            for h in browser::connected(&socket)? {
                println!(
                    "connected: {} (extension {})",
                    h["browser"]["name"].as_str().unwrap_or("unknown"),
                    h["extension"].as_str().unwrap_or("unknown"),
                );
            }
        }
        #[cfg(target_os = "macos")]
        CuaCommand::DriverMcp => nanocode_computer::embedded::serve_stdio().await?,
        CuaCommand::BrowserHost { .. } => {
            let socket = browser_socket(&home);
            nanocode_platform::spawn_blocking(move || browser::serve_host(&socket)).await??;
        }
    }
    Ok(())
}
