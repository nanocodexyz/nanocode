pub(crate) mod ax;
pub(crate) mod capture;

use crate::{
    App, Button, Chord, Direction,
    keys::{Key, Modifiers, mac},
    stream::{CachedWindow, DEFAULT_KEY_DELAY_US},
};
use ax::Element;
use std::{
    env, fs,
    io::Write,
    process::{Command, Stdio},
    sync::Mutex,
    thread,
    time::Duration,
};

const UNMAPPED_KEY: u16 = 0;
const MAX_AX_SUMMARY_NODES: usize = 128;
const LOCKED: &str = "The screen is locked, and macOS hides every app's windows until it is unlocked, so nothing ran.";

pub(crate) use ax::{
    WindowInfo, escape_pressed, focus_app, pid_alive, request_screen_recording, request_trust,
    screen_recording, trusted, window_snapshot,
};

pub(crate) fn ready() -> Result<(), String> {
    if !ax::trusted() {
        Err("Accessibility permission is required to control desktop apps, so nothing ran.".into())
    } else if ax::locked() {
        Err(LOCKED.into())
    } else {
        Ok(())
    }
}

pub(crate) fn apps() -> Vec<App> {
    let shown = ax::on_screen();
    ax::processes()
        .into_iter()
        .filter_map(|(pid, path)| {
            let bundle = app_bundle(&path)?;
            let (id, name, background) = ax::bundle_info(bundle);
            Some(App {
                name,
                id,
                path: bundle.to_owned(),
                pid: i64::from(pid),
                background,
                windows: shown.contains(&pid),
            })
        })
        .collect()
}

pub(crate) fn catalog() -> Vec<App> {
    app_dirs()
        .iter()
        .filter_map(|dir| fs::read_dir(dir).ok())
        .flat_map(|entries| entries.flatten())
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            name.ends_with(".app")
                .then(|| entry.path().to_string_lossy().into_owned())
        })
        .map(|path| {
            let (id, name, background) = ax::bundle_info(&path);
            App {
                name,
                id,
                path,
                background,
                ..App::default()
            }
        })
        .collect()
}

pub(crate) fn running_app(pid: i64) -> Result<App, String> {
    apps().into_iter().find(|a| a.pid == pid).ok_or_else(|| {
        format!("No running app has pid {pid}, so nothing ran; it may have quit. List apps with list_apps.")
    })
}

pub(crate) fn launch_app(wanted: &str) -> Result<App, String> {
    let trimmed = wanted.trim();
    if trimmed.is_empty() {
        return Err("launch_app needs bundle_id, launch_path or name, so nothing ran.".into());
    }
    let find = || {
        apps().into_iter().find(|a| {
            a.id.eq_ignore_ascii_case(trimmed)
                || a.path.eq_ignore_ascii_case(trimmed)
                || a.name.eq_ignore_ascii_case(trimmed)
        })
    };
    if let Some(app) = find() {
        return Ok(app);
    }
    let mut cmd = Command::new("/usr/bin/open");
    cmd.arg("-g");
    if trimmed.contains('/') || trimmed.ends_with(".app") {
        cmd.arg(trimmed);
    } else if trimmed.contains('.') {
        cmd.arg("-b").arg(trimmed);
    } else if let Some(path) = installed(trimmed) {
        cmd.arg(path);
    } else {
        cmd.arg("-a").arg(trimmed);
    }
    let status = cmd
        .status()
        .map_err(|e| format!("could not launch {trimmed}: {e}"))?;
    if !status.success() {
        return Err(format!("open could not launch {trimmed} ({status})"));
    }
    for _ in 0..40 {
        if let Some(app) = find() {
            return Ok(app);
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(format!(
        "{trimmed} did not appear in running apps after launch"
    ))
}

pub(crate) fn list_windows(wanted_pid: Option<i64>) -> Vec<WindowInfo> {
    ax::list_windows_cg(wanted_pid)
}

pub(crate) fn click_at_frame(
    pid: i64,
    cached: &CachedWindow,
    at: (f64, f64),
    button: Button,
    count: u32,
    modifiers: Modifiers,
    duration: Option<Duration>,
) -> String {
    ax::click_with(
        pid as i32,
        Some(cached.window_id),
        (cached.frame.0 + at.0, cached.frame.1 + at.1),
        button,
        count,
        mac::flags(modifiers),
        duration,
    );
    "Clicked.".into()
}

pub(crate) fn drag_at_frame(
    pid: i64,
    cached: &CachedWindow,
    from: (f64, f64),
    to: (f64, f64),
) -> String {
    ax::drag(
        pid as i32,
        Some(cached.window_id),
        (cached.frame.0 + from.0, cached.frame.1 + from.1),
        (cached.frame.0 + to.0, cached.frame.1 + to.1),
    );
    "Dragged.".into()
}

pub(crate) fn scroll_at_frame(
    pid: i64,
    cached: &CachedWindow,
    at: (f64, f64),
    direction: Direction,
    pixels: f64,
) -> String {
    let amount = pixels.round().max(1.0) as i32;
    let (h, v) = match direction {
        Direction::Up => (0, amount),
        Direction::Down => (0, -amount),
        Direction::Left => (amount, 0),
        Direction::Right => (-amount, 0),
    };
    ax::scroll(
        pid as i32,
        Some(cached.window_id),
        (cached.frame.0 + at.0, cached.frame.1 + at.1),
        h,
        v,
    );
    "Scrolled.".into()
}

pub(crate) fn press_key(
    pid: i64,
    chord: &Chord,
    duration: Option<Duration>,
) -> Result<String, String> {
    let (code, flags) = mac::code(chord)?;
    ax::press_key_for(pid as i32, code, flags, duration.unwrap_or(Duration::ZERO));
    Ok("Pressed key.".into())
}

pub(crate) fn type_keys(pid: i64, text: &str) -> String {
    let mut units = [0u16; 2];
    let key_delay = Duration::from_micros(DEFAULT_KEY_DELAY_US);
    for c in text.chars() {
        let chord = Chord {
            key: Key::Char(c),
            modifiers: Modifiers::default(),
        };
        let (code, flags) = mac::code(&chord).unwrap_or((UNMAPPED_KEY, 0));
        let unit = c.encode_utf16(&mut units);
        for down in [true, false] {
            ax::post_key(pid as i32, code, flags, down, Some(unit));
        }
        thread::sleep(key_delay);
    }
    "Typed text.".into()
}

pub(crate) fn clipboard_read() -> Result<String, String> {
    let out = Command::new("/usr/bin/pbpaste")
        .output()
        .map_err(|e| format!("pbpaste failed: {e}"))?;
    if !out.status.success() {
        return Err(format!("pbpaste failed ({})", out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub(crate) fn clipboard_write_text(text: &str) -> Result<(), String> {
    let mut child = Command::new("/usr/bin/pbcopy")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("pbcopy failed: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .map_err(|e| format!("pbcopy write failed: {e}"))?;
    }
    let status = child
        .wait()
        .map_err(|e| format!("pbcopy wait failed: {e}"))?;
    if !status.success() {
        return Err(format!("pbcopy failed ({status})"));
    }
    Ok(())
}

static PENDING_CLIP_RESTORE: Mutex<Option<thread::JoinHandle<()>>> = Mutex::new(None);

pub(crate) fn flush_pending_clipboard_restore() {
    if let Some(handle) = PENDING_CLIP_RESTORE.lock().ok().and_then(|mut s| s.take()) {
        let _ = handle.join();
    }
}

pub(crate) fn paste(pid: i64, text: &str) -> Result<String, String> {
    let saved = clipboard_read().ok();
    clipboard_write_text(text)?;
    thread::sleep(Duration::from_millis(12));
    let pressed = press_key(pid, &Chord::parse("cmd+v")?, None);
    let guard = crate::session::ClipboardGuard::new(saved, text);
    if let Ok(handle) = thread::Builder::new()
        .name("nanocode-clip-restore".into())
        .spawn(move || {
            thread::sleep(Duration::from_millis(180));
            let current = clipboard_read().ok();
            if let Some(prev) = guard.restore_value(current.as_deref()) {
                let _ = clipboard_write_text(prev);
            }
        })
        && let Ok(mut slot) = PENDING_CLIP_RESTORE.lock()
    {
        *slot = Some(handle);
    }
    pressed?;
    Ok("Pasted text.".into())
}

pub(crate) fn capture_ax_nodes(pid: i64) -> Vec<(crate::ax_diff::AxNode, Element)> {
    let Some(app) = Element::application(pid as i32) else {
        return Vec::new();
    };
    let Some(win) = ["AXFocusedWindow", "AXMainWindow"]
        .into_iter()
        .find_map(|attr| app.element(attr).filter(Element::is_window))
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut stack = vec![(win, 0usize)];
    while let Some((el, depth)) = stack.pop() {
        if out.len() >= MAX_AX_SUMMARY_NODES {
            break;
        }
        let role = el.text("AXRole").unwrap_or_default();
        let title = el
            .text("AXTitle")
            .or_else(|| el.text("AXDescription"))
            .unwrap_or_default();
        let value = el.text("AXValue").unwrap_or_default();
        let actions = el.actions();
        let frame = el.frame();
        if depth < 6 {
            for child in el.elements("AXChildren", 64).into_iter().rev() {
                stack.push((child, depth + 1));
            }
        }
        if !title.is_empty() || !value.is_empty() || !actions.is_empty() {
            let index = out.len();
            out.push((
                crate::ax_diff::AxNode {
                    index,
                    role,
                    title,
                    value,
                    actions,
                    frame,
                },
                el,
            ));
        }
    }
    out
}

fn ax_node_at(pid: i64, index: usize) -> Result<(crate::ax_diff::AxNode, Element), String> {
    capture_ax_nodes(pid)
        .into_iter()
        .nth(index)
        .ok_or_else(|| format!("AX element_index {index} out of range, so nothing ran."))
}

pub(crate) fn set_value_by_index(pid: i64, index: usize, value: &str) -> Result<String, String> {
    ax_node_at(pid, index)?
        .1
        .set_string_attribute("AXValue", value)
        .map_err(|e| format!("AX set_value failed (AXError {e})"))?;
    Ok(format!("Set value on element {index}."))
}

pub(crate) fn select_text_by_index(pid: i64, index: usize, text: &str) -> Result<String, String> {
    ax_node_at(pid, index)?
        .1
        .set_string_attribute("AXSelectedText", text)
        .map_err(|e| format!("AX select_text failed (AXError {e})"))?;
    Ok(format!("Selected text on element {index}."))
}

pub(crate) fn perform_secondary_action_by_index(
    pid: i64,
    index: usize,
    action: &str,
) -> Result<String, String> {
    let (node, el) = ax_node_at(pid, index)?;
    let wanted = action.trim();
    let resolved = node
        .actions
        .iter()
        .find(|c| {
            c.eq_ignore_ascii_case(wanted)
                || c.strip_prefix("AX")
                    .is_some_and(|s| s.eq_ignore_ascii_case(wanted))
        })
        .map_or(wanted, String::as_str);
    el.perform_action(resolved)
        .map_err(|e| format!("AX perform_action({resolved}) failed (AXError {e})"))?;
    Ok(format!("Performed {resolved} on element {index}."))
}

pub(crate) fn click_ax_element(
    pid: i64,
    cached: &CachedWindow,
    index: usize,
    button: Button,
    count: u32,
    modifiers: Modifiers,
    duration: Option<Duration>,
) -> Result<(String, Option<(f64, f64)>), String> {
    let (node, el) = ax_node_at(pid, index)?;
    let center = node.frame.map(|(x, y, w, h)| {
        (
            (x - cached.frame.0 + w / 2.0).max(0.0),
            (y - cached.frame.1 + h / 2.0).max(0.0),
        )
    });
    if button == Button::Left
        && count == 1
        && modifiers == Modifiers::default()
        && duration.is_none()
        && node.actions.iter().any(|a| a == "AXPress")
        && el.perform_action("AXPress").is_ok()
    {
        return Ok((format!("Pressed element {index}."), center));
    }
    let at = center.ok_or_else(|| {
        format!("AX element_index {index} has no frame on screen, so nothing ran.")
    })?;
    Ok((
        click_at_frame(pid, cached, at, button, count, modifiers, duration),
        Some(at),
    ))
}

fn app_bundle(path: &str) -> Option<&str> {
    let index = path.find(".app/Contents/MacOS/")?;
    let bundle = &path[..index + 4];
    let rest = &path[index + ".app/Contents/MacOS/".len()..];
    (!rest.contains('/') && !bundle[..bundle.len() - 4].contains(".app/")).then_some(bundle)
}

fn installed(name: &str) -> Option<String> {
    let file = format!("{}.app", name.trim_end_matches(".app"));
    app_dirs().iter().find_map(|dir| {
        fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
            let entry_name = entry.file_name().into_string().ok()?;
            entry_name
                .eq_ignore_ascii_case(&file)
                .then(|| format!("{dir}/{entry_name}"))
        })
    })
}

fn app_dirs() -> [String; 5] {
    let home = env::var("HOME").unwrap_or_default();
    [
        "/Applications".to_owned(),
        "/Applications/Utilities".to_owned(),
        "/System/Applications".to_owned(),
        "/System/Applications/Utilities".to_owned(),
        format!("{home}/Applications"),
    ]
}
