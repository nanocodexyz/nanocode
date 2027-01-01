use std::{
    fs::File,
    io::{self, IsTerminal},
    os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd},
    process::Command,
    sync::LazyLock,
};

use nanocode_sync::Slot;
use nanocode_sys::unix::{Termios, window_size};

static ORIGINAL_MODE: LazyLock<Slot<Termios>> = LazyLock::new(Slot::default);

pub enum Tty {
    Standard(io::Stdin),
    Device(File),
}

impl AsRawFd for Tty {
    fn as_raw_fd(&self) -> RawFd {
        match self {
            Self::Standard(stdin) => stdin.as_raw_fd(),
            Self::Device(file) => file.as_raw_fd(),
        }
    }
}

impl AsFd for Tty {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Standard(stdin) => stdin.as_fd(),
            Self::Device(file) => file.as_fd(),
        }
    }
}

pub fn tty() -> io::Result<Tty> {
    let stdin = io::stdin();
    if stdin.is_terminal() {
        return Ok(Tty::Standard(stdin));
    }
    File::options()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map(Tty::Device)
}

#[must_use]
pub fn raw_mode_enabled() -> bool {
    !ORIGINAL_MODE.is_empty()
}

pub fn enable_raw_mode() -> io::Result<()> {
    if raw_mode_enabled() {
        return Ok(());
    }
    let tty = tty()?;
    let original = uninterrupted(|| nanocode_sys::unix::terminal_attributes(&tty))?;
    let mut raw = original.clone();
    raw.make_raw();
    uninterrupted(|| nanocode_sys::unix::set_terminal_attributes(&tty, &raw))?;
    assert!(ORIGINAL_MODE.put(original).is_none());
    Ok(())
}

pub fn disable_raw_mode() -> io::Result<()> {
    let Some(original) = ORIGINAL_MODE.take() else {
        return Ok(());
    };
    let restored = tty().and_then(|tty| {
        uninterrupted(|| nanocode_sys::unix::set_terminal_attributes(&tty, &original))
    });
    if restored.is_err() {
        ORIGINAL_MODE.put(original);
    }
    restored
}

pub fn size() -> io::Result<(u16, u16)> {
    let window = window_size(io::stdout())
        .or_else(|_| File::open("/dev/tty").and_then(|device| window_size(&device)));
    if let Ok(window) = window {
        return Ok((window.columns, window.rows));
    }
    let tput = |cap| {
        let out = Command::new("tput").arg(cap).output().ok()?;
        String::from_utf8(out.stdout)
            .ok()?
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|&v| v > 0)
    };
    match (tput("cols"), tput("lines")) {
        (Some(cols), Some(rows)) => Ok((cols, rows)),
        _ => Err(io::Error::last_os_error()),
    }
}

pub(crate) fn readable_now(fd: BorrowedFd<'_>) -> io::Result<bool> {
    uninterrupted(|| nanocode_sys::unix::readable_now(fd))
}

fn uninterrupted<T>(mut call: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match call() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            done => return done,
        }
    }
}
