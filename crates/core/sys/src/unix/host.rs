use super::{checked, checked_unit};
use crate::libc;
use std::{
    ffi::{CString, OsString},
    fs::File,
    io,
    os::{
        fd::AsRawFd,
        unix::ffi::{OsStrExt, OsStringExt},
    },
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UserEntry {
    pub name: String,
    pub home: PathBuf,
    pub shell: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SystemRelease {
    pub name: OsString,
    pub release: OsString,
}

#[must_use]
pub fn user_id() -> u32 {
    unsafe { libc::getuid() }
}

#[must_use]
pub fn process_group() -> i32 {
    unsafe { libc::getpgrp() }
}

#[cfg(target_os = "linux")]
fn database(path: &str) -> io::Result<Vec<u8>> {
    match std::fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        res => res,
    }
}

#[cfg(target_os = "linux")]
fn passwd_entry(found: impl Fn(&[u8], &[u8]) -> bool) -> io::Result<Option<UserEntry>> {
    Ok(database("/etc/passwd")?
        .split(|&b| b == b'\n')
        .find_map(|line| {
            let fields: Vec<&[u8]> = line.split(|&b| b == b':').collect();
            let [name, _, id, _, _, home, shell] = fields[..] else {
                return None;
            };
            found(name, id).then(|| UserEntry {
                name: String::from_utf8_lossy(name).into_owned(),
                home: PathBuf::from(OsString::from_vec(home.to_vec())),
                shell: PathBuf::from(OsString::from_vec(shell.to_vec())),
            })
        }))
}

#[cfg(target_os = "linux")]
pub fn user_entry(user_id: u32) -> io::Result<Option<UserEntry>> {
    let id = user_id.to_string();
    passwd_entry(|_, entry| entry == id.as_bytes())
}

#[cfg(target_os = "linux")]
pub fn user_entry_named(name: &[u8]) -> io::Result<Option<UserEntry>> {
    passwd_entry(|entry, _| entry == name)
}

#[cfg(target_os = "linux")]
pub fn group_name(group_id: u32) -> io::Result<Option<Vec<u8>>> {
    let id = group_id.to_string();
    Ok(database("/etc/group")?
        .split(|&b| b == b'\n')
        .find_map(|line| {
            let mut fields = line.split(|&b| b == b':');
            let name = fields.next()?;
            (fields.nth(1)? == id.as_bytes()).then(|| name.to_vec())
        }))
}

#[cfg(not(target_os = "linux"))]
pub fn user_entry(user_id: u32) -> io::Result<Option<UserEntry>> {
    let cap = usize::try_from(unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) })
        .ok()
        .filter(|&n| n > 0)
        .unwrap_or(16_384);
    let mut buffer: Vec<libc::c_char> = Vec::with_capacity(cap);
    let c_bytes = |ptr: *const libc::c_char| -> Vec<u8> {
        if ptr.is_null() {
            Vec::new()
        } else {
            unsafe { std::ffi::CStr::from_ptr(ptr) }.to_bytes().to_vec()
        }
    };
    loop {
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        let status = unsafe {
            libc::getpwuid_r(
                user_id,
                entry.as_mut_ptr(),
                buffer.as_mut_ptr(),
                buffer.capacity(),
                &raw mut found,
            )
        };
        if status == 0 {
            if found.is_null() {
                return Ok(None);
            }
            let entry = unsafe { entry.assume_init() };
            return Ok(Some(UserEntry {
                name: String::from_utf8_lossy(&c_bytes(entry.pw_name)).into_owned(),
                home: PathBuf::from(OsString::from_vec(c_bytes(entry.pw_dir))),
                shell: PathBuf::from(OsString::from_vec(c_bytes(entry.pw_shell))),
            }));
        }
        let doubled = buffer.capacity().saturating_mul(2);
        if status != libc::ERANGE || doubled > 1_048_576 {
            return Err(io::Error::from_raw_os_error(status));
        }
        buffer.reserve_exact(doubled - buffer.len());
    }
}

pub fn system_release() -> io::Result<SystemRelease> {
    let mut names = std::mem::MaybeUninit::<libc::utsname>::uninit();
    checked(unsafe { libc::uname(names.as_mut_ptr()) })?;
    let names = unsafe { names.assume_init() };
    let field = |bytes: &[libc::c_char]| {
        OsString::from_vec(
            bytes
                .iter()
                .take_while(|&&b| b != 0)
                .map(|b| b.to_ne_bytes()[0])
                .collect(),
        )
    };
    Ok(SystemRelease {
        name: field(&names.sysname),
        release: field(&names.release),
    })
}

pub fn host_name() -> io::Result<OsString> {
    let mut buffer = vec![0_u8; 256];
    checked(unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) })?;
    *buffer.last_mut().unwrap() = 0;
    buffer.truncate(buffer.iter().position(|&b| b == 0).unwrap());
    Ok(OsString::from_vec(buffer))
}

pub fn signal_process(process_id: i32, signal: i32) -> io::Result<()> {
    checked_unit(unsafe { libc::kill(process_id, signal) })
}

pub fn probe_process(process_id: i32) -> io::Result<()> {
    signal_process(process_id, 0)
}

pub fn process_group_of(process_id: i32) -> io::Result<i32> {
    checked(unsafe { libc::getpgid(process_id) })
}

pub fn session_of(process_id: i32) -> io::Result<i32> {
    checked(unsafe { libc::getsid(process_id) })
}

#[cfg(target_os = "macos")]
pub fn process_ids() -> io::Result<Vec<i32>> {
    loop {
        let count = checked(unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) })?;
        let mut ids = vec![0; usize::try_from(count).map_err(io::Error::other)? + 1];
        let bytes = libc::c_int::try_from(size_of_val(ids.as_slice())).map_err(io::Error::other)?;
        let listed = checked(unsafe { libc::proc_listallpids(ids.as_mut_ptr().cast(), bytes) })?;
        let listed = usize::try_from(listed).map_err(io::Error::other)?;
        if listed < ids.len() {
            ids.truncate(listed);
            return Ok(ids);
        }
    }
}

#[cfg(target_os = "macos")]
pub fn argument_bytes_limit() -> io::Result<usize> {
    let mut name = [libc::CTL_KERN, libc::KERN_ARGMAX];
    let (mut limit, mut size) = (0 as libc::c_int, size_of::<libc::c_int>());
    checked(unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            2,
            (&raw mut limit).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    })?;
    usize::try_from(limit).map_err(io::Error::other)
}

#[cfg(target_os = "macos")]
pub fn process_arguments(process_id: i32, buffer: &mut [u8]) -> io::Result<usize> {
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, process_id];
    let mut size = buffer.len();
    checked(unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    })?;
    Ok(size)
}

pub fn signal_group(group_id: i32, signal: i32) -> io::Result<()> {
    checked_unit(unsafe { libc::killpg(group_id, signal) })
}

pub fn sync_file(file: &File) -> io::Result<()> {
    checked_unit(unsafe { libc::fsync(file.as_raw_fd()) })
}

#[cfg(target_vendor = "apple")]
pub fn barrier_sync_file(file: &File) -> io::Result<()> {
    checked_unit(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) })
}

pub fn available_bytes(path: &Path) -> io::Result<u64> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    checked(unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) })?;
    let stats = unsafe { stats.assume_init() };
    #[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
    Ok((stats.f_bavail as u64).saturating_mul(u64::from(stats.f_frsize)))
}

pub fn redirect_output(file: &File) -> io::Result<()> {
    checked_unit(unsafe { libc::dup2(file.as_raw_fd(), libc::STDOUT_FILENO) })?;
    checked_unit(unsafe { libc::dup2(file.as_raw_fd(), libc::STDERR_FILENO) })
}

pub fn thread_cpu_time() -> io::Result<Duration> {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    checked(unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, time.as_mut_ptr()) })?;
    let time = unsafe { time.assume_init() };
    let ovf = |_| io::Error::from_raw_os_error(libc::EOVERFLOW);
    let (secs, nanos) = (
        u64::try_from(time.tv_sec).map_err(ovf)?,
        u64::try_from(time.tv_nsec).map_err(ovf)?,
    );
    assert!(nanos < 1_000_000_000);
    Ok(Duration::new(secs, nanos as u32))
}

#[cfg(target_os = "linux")]
pub fn forbid_core_dumps() -> io::Result<()> {
    checked_unit(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) })
}
