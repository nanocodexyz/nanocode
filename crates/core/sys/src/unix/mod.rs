use crate::libc;
#[cfg(target_os = "linux")]
pub mod confine;
mod host;
pub mod poll;
pub mod signal;

pub use host::*;

use std::{
    io,
    mem::MaybeUninit,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::process::CommandExt,
    },
    process::Command,
};

fn checked(result: libc::c_int) -> io::Result<libc::c_int> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn checked_unit(result: libc::c_int) -> io::Result<()> {
    checked(result).map(drop)
}

fn raw(fd: &impl AsFd) -> RawFd {
    fd.as_fd().as_raw_fd()
}

pub fn read(fd: impl AsFd, buffer: &mut [u8]) -> io::Result<usize> {
    let read = unsafe { libc::read(raw(&fd), buffer.as_mut_ptr().cast(), buffer.len()) };
    if read < 0 {
        return Err(io::Error::last_os_error());
    }
    let read = usize::try_from(read).expect("a successful read returns a count");
    assert!(
        read <= buffer.len(),
        "a read returns at most the buffer's length"
    );
    Ok(read)
}

pub fn set_close_on_exec(fd: impl AsFd, close: bool) -> io::Result<()> {
    checked_unit(unsafe {
        libc::fcntl(
            raw(&fd),
            libc::F_SETFD,
            if close { libc::FD_CLOEXEC } else { 0 },
        )
    })
}

pub fn status_flags(fd: impl AsFd) -> io::Result<libc::c_int> {
    checked(unsafe { libc::fcntl(raw(&fd), libc::F_GETFL) })
}

pub fn set_status_flags(fd: impl AsFd, flags: libc::c_int) -> io::Result<()> {
    checked_unit(unsafe { libc::fcntl(raw(&fd), libc::F_SETFL, flags) })
}

pub fn set_nonblocking(fd: impl AsFd, nonblocking: bool) -> io::Result<()> {
    let mut value = libc::c_int::from(nonblocking);
    checked_unit(unsafe { libc::ioctl(raw(&fd), libc::FIONBIO, &raw mut value) })
}

pub fn set_tcp_user_timeout(socket: impl AsFd, timeout: std::time::Duration) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let (name, value) = (
        libc::TCP_USER_TIMEOUT,
        libc::c_uint::try_from(timeout.as_millis()).map_err(io::Error::other)?,
    );
    #[cfg(target_vendor = "apple")]
    let (name, value) = (
        libc::TCP_RXT_CONNDROPTIME,
        libc::c_int::try_from(timeout.as_secs()).map_err(io::Error::other)?,
    );
    assert!(!timeout.is_zero());
    let length = libc::socklen_t::try_from(size_of_val(&value)).expect("an int is short");
    checked_unit(unsafe {
        libc::setsockopt(
            raw(&socket),
            libc::IPPROTO_TCP,
            name,
            (&raw const value).cast(),
            length,
        )
    })
}

pub fn duplicate_close_on_exec(fd: impl AsFd, lowest: RawFd) -> io::Result<OwnedFd> {
    let dup = checked(unsafe { libc::fcntl(raw(&fd), libc::F_DUPFD_CLOEXEC, lowest) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

pub fn redirect_input(fd: impl AsFd) -> io::Result<()> {
    checked_unit(unsafe { libc::dup2(raw(&fd), libc::STDIN_FILENO) })
}

pub fn inherited_descriptor(descriptor: RawFd) -> io::Result<OwnedFd> {
    checked(unsafe { libc::fcntl(descriptor, libc::F_GETFD) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
}

pub fn reap_children() {
    while !(unsafe { libc::waitpid(-1, std::ptr::null_mut(), 0) } == -1
        && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD))
    {}
}

pub fn readable_now(fd: BorrowedFd<'_>) -> io::Result<bool> {
    let mut descriptor = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    Ok(checked(unsafe { libc::poll(&raw mut descriptor, 1, 0) })? > 0)
}

#[derive(Clone)]
pub struct Termios(libc::termios);

impl Termios {
    pub const fn make_raw(&mut self) {
        self.0.c_iflag &= !(libc::IGNBRK
            | libc::BRKINT
            | libc::PARMRK
            | libc::ISTRIP
            | libc::INLCR
            | libc::IGNCR
            | libc::ICRNL
            | libc::IXON);
        self.0.c_oflag &= !libc::OPOST;
        self.0.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG | libc::IEXTEN);
        self.0.c_cflag = (self.0.c_cflag & !(libc::CSIZE | libc::PARENB)) | libc::CS8;
        self.0.c_cc[libc::VMIN] = 1;
        self.0.c_cc[libc::VTIME] = 0;
    }

    #[must_use]
    pub const fn end_of_file(&self) -> u8 {
        self.0.c_cc[libc::VEOF]
    }
}

pub fn terminal_attributes(fd: impl AsFd) -> io::Result<Termios> {
    let mut attr = MaybeUninit::<libc::termios>::uninit();
    checked(unsafe { libc::tcgetattr(raw(&fd), attr.as_mut_ptr()) })?;
    Ok(Termios(unsafe { attr.assume_init() }))
}

pub fn set_terminal_attributes(fd: impl AsFd, attributes: &Termios) -> io::Result<()> {
    checked_unit(unsafe { libc::tcsetattr(raw(&fd), libc::TCSANOW, &raw const attributes.0) })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowSize {
    pub rows: u16,
    pub columns: u16,
}

pub fn window_size(fd: impl AsFd) -> io::Result<WindowSize> {
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    checked(unsafe { libc::ioctl(raw(&fd), libc::TIOCGWINSZ, &raw mut size) })?;
    Ok(WindowSize {
        rows: size.ws_row,
        columns: size.ws_col,
    })
}

pub fn set_window_size(fd: impl AsFd, size: WindowSize) -> io::Result<()> {
    let raw_size = libc::winsize {
        ws_row: size.rows,
        ws_col: size.columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    checked_unit(unsafe { libc::ioctl(raw(&fd), libc::TIOCSWINSZ, &raw const raw_size) })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn open_pseudoterminal() -> io::Result<(OwnedFd, OwnedFd)> {
    let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
    let controller = match checked(unsafe { libc::open(c"/dev/ptmx".as_ptr(), flags) }) {
        Ok(fd) => unsafe { OwnedFd::from_raw_fd(fd) },
        Err(e) if e.raw_os_error() == Some(libc::ENOSPC) => {
            return Err(io::Error::from_raw_os_error(libc::EAGAIN));
        }
        Err(e) => return Err(e),
    };
    let (mut unlock, mut number): (libc::c_int, libc::c_uint) = (0, 0);
    checked(unsafe { libc::ioctl(raw(&controller), libc::TIOCSPTLCK, &raw mut unlock) })?;
    checked(unsafe { libc::ioctl(raw(&controller), libc::TIOCGPTN, &raw mut number) })?;
    let path = std::ffi::CString::new(format!("/dev/pts/{number}"))
        .expect("a terminal path has no zero byte");
    let terminal = checked(unsafe { libc::open(path.as_ptr(), flags) })?;
    Ok((controller, unsafe { OwnedFd::from_raw_fd(terminal) }))
}

#[cfg(target_vendor = "apple")]
pub fn open_pseudoterminal() -> io::Result<(OwnedFd, OwnedFd)> {
    let controller = unsafe {
        OwnedFd::from_raw_fd(checked(libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY))?)
    };
    set_close_on_exec(&controller, true)?;
    checked(unsafe { libc::grantpt(raw(&controller)) })?;
    checked(unsafe { libc::unlockpt(raw(&controller)) })?;
    let mut name = [0_u8; 128];
    checked(unsafe {
        libc::ioctl(
            raw(&controller),
            libc::TIOCPTYGNAME.into(),
            name.as_mut_ptr(),
        )
    })?;
    let path = std::ffi::CStr::from_bytes_until_nul(&name).map_err(io::Error::other)?;
    let terminal = checked(unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    })?;
    Ok((controller, unsafe { OwnedFd::from_raw_fd(terminal) }))
}

pub fn lead_session(command: &mut Command, default_signals: &'static [libc::c_int]) {
    unsafe {
        command.pre_exec(move || {
            for &signal in default_signals {
                if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                    return Err(io::Error::last_os_error());
                }
            }
            checked(libc::setsid())?;
            checked_unit(libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0))
        })
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limit {
    pub current: Option<u64>,
    pub maximum: Option<u64>,
}

#[must_use]
pub fn open_file_limit() -> Limit {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) },
        0,
        "getrlimit of RLIMIT_NOFILE does not fail"
    );
    let opt = |v: libc::rlim_t| (v != libc::RLIM_INFINITY).then_some(v);
    Limit {
        current: opt(limit.rlim_cur),
        maximum: opt(limit.rlim_max),
    }
}

pub fn set_open_file_limit(limit: Limit) -> io::Result<()> {
    let raw_limit = libc::rlimit {
        rlim_cur: limit.current.unwrap_or(libc::RLIM_INFINITY),
        rlim_max: limit.maximum.unwrap_or(libc::RLIM_INFINITY),
    };
    checked_unit(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const raw_limit) })
}

#[cfg(target_os = "linux")]
fn fitted<T: TryFrom<U>, U>(value: U) -> T {
    T::try_from(value).unwrap_or_else(|_| panic!("a socket control length fits its field"))
}

#[cfg(target_os = "linux")]
fn descriptor_message(
    byte: &mut [u8; 1],
    slice: &mut libc::iovec,
    control: &mut Vec<u64>,
) -> libc::msghdr {
    let space = usize::try_from(unsafe {
        libc::CMSG_SPACE(u32::try_from(size_of::<RawFd>()).expect("a descriptor fits"))
    })
    .expect("the space fits");
    control.resize(space.div_ceil(size_of::<u64>()), 0);
    *slice = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: byte.len(),
    };
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = slice;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = fitted(space);
    message
}

#[cfg(target_os = "linux")]
pub fn send_descriptor(socket: impl AsFd, descriptor: BorrowedFd<'_>) -> io::Result<()> {
    let (mut byte, mut control) = ([0_u8], Vec::new());
    let mut slice = libc::iovec {
        iov_base: std::ptr::null_mut(),
        iov_len: 0,
    };
    let message = descriptor_message(&mut byte, &mut slice, &mut control);
    let header = unsafe { libc::CMSG_FIRSTHDR(&raw const message) };
    assert!(!header.is_null(), "the control buffer holds one header");
    let fd_bytes = u32::try_from(size_of::<RawFd>()).expect("a descriptor fits");
    unsafe {
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = fitted(libc::CMSG_LEN(fd_bytes));
        libc::CMSG_DATA(header)
            .cast::<RawFd>()
            .write_unaligned(descriptor.as_raw_fd());
    }
    if unsafe { libc::sendmsg(raw(&socket), &raw const message, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn receive_descriptor(socket: impl AsFd) -> io::Result<Option<OwnedFd>> {
    let (mut byte, mut control) = ([0_u8], Vec::new());
    let mut slice = libc::iovec {
        iov_base: std::ptr::null_mut(),
        iov_len: 0,
    };
    let mut message = descriptor_message(&mut byte, &mut slice, &mut control);
    if unsafe { libc::recvmsg(raw(&socket), &raw mut message, libc::MSG_CMSG_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut found = None;
    let mut header = unsafe { libc::CMSG_FIRSTHDR(&raw const message) };
    while !header.is_null() {
        let (level, kind, length) = unsafe {
            (
                (*header).cmsg_level,
                (*header).cmsg_type,
                (*header).cmsg_len,
            )
        };
        let offset = unsafe { libc::CMSG_DATA(header).offset_from(header.cast::<u8>()) };
        let data_bytes = fitted::<usize, _>(length)
            .checked_sub(usize::try_from(offset).expect("data follows its header"))
            .expect("a control message is at least its header");
        if level == libc::SOL_SOCKET && kind == libc::SCM_RIGHTS {
            for index in 0..data_bytes / size_of::<RawFd>() {
                let fd = unsafe {
                    libc::CMSG_DATA(header)
                        .cast::<RawFd>()
                        .add(index)
                        .read_unaligned()
                };
                let owned = unsafe { OwnedFd::from_raw_fd(fd) };
                found.get_or_insert(owned);
            }
        }
        header = unsafe { libc::CMSG_NXTHDR(&raw const message, header) };
    }
    Ok(found)
}
