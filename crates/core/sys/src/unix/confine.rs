use crate::libc;
use std::{
    io,
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
};

const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
const LANDLOCK_RULE_PATH_BENEATH: libc::c_int = 1;
const LANDLOCK_RULE_NET_PORT: libc::c_int = 2;
const NO_FLAGS: u32 = 0;

#[repr(C)]
struct RulesetAttributes {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct PathBeneathAttributes {
    allowed_access: u64,
    parent_fd: i32,
}

#[repr(C)]
struct NetPortAttributes {
    allowed_access: u64,
    port: u64,
}

fn zero_ok(result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn nonneg(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn add_rule<T>(ruleset: impl AsFd, kind: libc::c_int, attr: &T) -> io::Result<()> {
    zero_ok(unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset.as_fd().as_raw_fd(),
            kind,
            std::ptr::from_ref(attr),
            NO_FLAGS,
        )
    } as libc::c_int)
}

pub fn landlock_abi_version() -> io::Result<i32> {
    nonneg(unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttributes>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    } as libc::c_int)
}

pub fn landlock_create_ruleset(
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
) -> io::Result<OwnedFd> {
    let attr = RulesetAttributes {
        handled_access_fs,
        handled_access_net,
        scoped,
    };
    let fd = nonneg(unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &raw const attr,
            size_of::<RulesetAttributes>(),
            NO_FLAGS,
        )
    } as libc::c_int)?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn landlock_add_path_beneath_rule(
    ruleset: impl AsFd,
    parent: impl AsFd,
    allowed_access: u64,
) -> io::Result<()> {
    add_rule(
        ruleset,
        LANDLOCK_RULE_PATH_BENEATH,
        &PathBeneathAttributes {
            allowed_access,
            parent_fd: parent.as_fd().as_raw_fd(),
        },
    )
}

pub fn landlock_add_net_port_rule(
    ruleset: impl AsFd,
    port: u64,
    allowed_access: u64,
) -> io::Result<()> {
    add_rule(
        ruleset,
        LANDLOCK_RULE_NET_PORT,
        &NetPortAttributes {
            allowed_access,
            port,
        },
    )
}

pub fn landlock_restrict_self(ruleset: impl AsFd, flags: u32) -> io::Result<()> {
    zero_ok(unsafe {
        libc::syscall(
            libc::SYS_landlock_restrict_self,
            ruleset.as_fd().as_raw_fd(),
            flags,
        )
    } as libc::c_int)
}

pub fn is_directory(fd: impl AsFd) -> io::Result<bool> {
    let mut status = std::mem::MaybeUninit::<libc::stat>::uninit();
    zero_ok(unsafe { libc::fstat(fd.as_fd().as_raw_fd(), status.as_mut_ptr()) })?;
    Ok(unsafe { status.assume_init() }.st_mode & libc::S_IFMT == libc::S_IFDIR)
}

pub fn set_no_new_privileges() -> io::Result<()> {
    zero_ok(unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) })
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SocketFilter {
    pub code: u16,
    pub jt: u8,
    pub jf: u8,
    pub k: u32,
}

#[repr(C)]
struct SocketFilterProgram {
    length: libc::c_ushort,
    filter: *const SocketFilter,
}

#[derive(Debug)]
pub enum SeccompError {
    EmptyFilter,
    TooLong(usize),
    NoNewPrivileges(io::Error),
    Seccomp(io::Error),
    ThreadSync(libc::c_long),
}

impl std::fmt::Display for SeccompError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyFilter => f.write_str("Cannot install empty filter."),
            Self::TooLong(length) => write!(
                f,
                "a seccomp filter of {length} instructions does not fit the kernel's 16-bit length"
            ),
            Self::NoNewPrivileges(error) => write!(f, "Error calling `prctl`: {error}"),
            Self::Seccomp(error) => write!(f, "Error calling `seccomp`: {error}"),
            Self::ThreadSync(thread) => {
                write!(
                    f,
                    "Seccomp filter synchronization failed in thread `{thread}`"
                )
            }
        }
    }
}

impl std::error::Error for SeccompError {}

pub fn install_seccomp_filter(program: &[SocketFilter]) -> Result<(), SeccompError> {
    if program.is_empty() {
        return Err(SeccompError::EmptyFilter);
    }
    let length = libc::c_ushort::try_from(program.len())
        .map_err(|_| SeccompError::TooLong(program.len()))?;
    set_no_new_privileges().map_err(SeccompError::NoNewPrivileges)?;
    let filter = SocketFilterProgram {
        length,
        filter: program.as_ptr(),
    };
    let result = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::c_ulong::from(NO_FLAGS),
            &raw const filter,
        )
    };
    if result < 0 {
        Err(SeccompError::Seccomp(io::Error::last_os_error()))
    } else if result > 0 {
        Err(SeccompError::ThreadSync(result))
    } else {
        Ok(())
    }
}
