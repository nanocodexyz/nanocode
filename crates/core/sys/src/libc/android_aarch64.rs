use super::*;
pub type Ioctl = c_int;
pub type clock_t = c_long;
pub type dev_t = c_ulong;
pub type fsblkcnt_t = c_ulong;
pub type fsfilcnt_t = c_ulong;
pub type idtype_t = c_int;
pub type ino_t = c_ulong;
pub type nfds_t = c_uint;
pub type nlink_t = u32;
pub type off64_t = i64;
pub type off_t = c_long;
pub type posix_spawn_file_actions_t = *mut c_void;
pub type posix_spawnattr_t = *mut c_void;
pub type pthread_key_t = c_int;
pub type pthread_t = c_long;
pub type rlim_t = c_ulong;
pub type suseconds_t = c_long;
pub type time_t = c_long;
pub type wchar_t = u32;
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct cmsghdr {
    pub cmsg_len: size_t,
    pub cmsg_level: c_int,
    pub cmsg_type: c_int,
}
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct epoll_event {
    pub events: u32,
    pub u64: u64,
}
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct msghdr {
    pub msg_name: *mut c_void,
    pub msg_namelen: socklen_t,
    pub msg_iov: *mut iovec,
    pub msg_iovlen: size_t,
    pub msg_control: *mut c_void,
    pub msg_controllen: size_t,
    pub msg_flags: c_int,
}
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct pthread_attr_t {
    pub flags: u32,
    pub stack_base: *mut c_void,
    pub stack_size: size_t,
    pub guard_size: size_t,
    pub sched_policy: i32,
    pub sched_priority: i32,
    pub(super) __reserved: Padding<[c_char; 16]>,
}
#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub struct rusage {
    pub ru_utime: timeval,
    pub ru_stime: timeval,
    pub ru_maxrss: c_long,
    pub ru_ixrss: c_long,
    pub ru_idrss: c_long,
    pub ru_isrss: c_long,
    pub ru_minflt: c_long,
    pub ru_majflt: c_long,
    pub ru_nswap: c_long,
    pub ru_inblock: c_long,
    pub ru_oublock: c_long,
    pub ru_msgsnd: c_long,
    pub ru_msgrcv: c_long,
    pub ru_nsignals: c_long,
    pub ru_nvcsw: c_long,
    pub ru_nivcsw: c_long,
}
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct sched_param {
    pub sched_priority: c_int,
}
#[derive(Clone, Copy)]
#[repr(C)]
pub(super) union sifields {
    pub(super) _align_pointer: *mut c_void,
    pub(super) sigchld: sifields_sigchld,
}
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(super) struct sifields_sigchld {
    pub(super) si_pid: pid_t,
    pub(super) si_uid: uid_t,
    pub(super) si_status: c_int,
    pub(super) si_utime: c_long,
    pub(super) si_stime: c_long,
}
#[derive(Clone, Copy, Debug)]
#[repr(C)]
#[allow(unpredictable_function_pointer_comparisons)]
pub struct sigaction {
    pub sa_flags: c_int,
    pub sa_sigaction: sighandler_t,
    pub sa_mask: sigset_t,
    pub sa_restorer: Option<extern "C" fn()>,
}
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(super) struct siginfo_f {
    pub(super) _siginfo_base: [c_int; 3],
    pub(super) sifields: sifields,
}
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct siginfo_t {
    pub si_signo: c_int,
    pub si_errno: c_int,
    pub si_code: c_int,
    pub _pad: [c_int; 29],
    pub(super) _align: [usize; 0],
}
impl siginfo_t {
    pub unsafe fn si_addr(&self) -> *mut c_void {
        unsafe {
            #[repr(C)]
            struct siginfo_sigfault {
                pub(super) _si_signo: c_int,
                pub(super) _si_errno: c_int,
                pub(super) _si_code: c_int,
                pub(super) si_addr: *mut c_void,
            }
            (*(self as *const siginfo_t).cast::<siginfo_sigfault>()).si_addr
        }
    }
    pub unsafe fn si_value(&self) -> sigval {
        unsafe {
            #[repr(C)]
            struct siginfo_timer {
                pub(super) _si_signo: c_int,
                pub(super) _si_errno: c_int,
                pub(super) _si_code: c_int,
                pub(super) _si_tid: c_int,
                pub(super) _si_overrun: c_int,
                pub(super) si_sigval: sigval,
            }
            (*(self as *const siginfo_t).cast::<siginfo_timer>()).si_sigval
        }
    }
}
impl siginfo_t {
    unsafe fn sifields(&self) -> &sifields {
        unsafe { &(*(self as *const siginfo_t).cast::<siginfo_f>()).sifields }
    }
    pub unsafe fn si_pid(&self) -> pid_t {
        unsafe { self.sifields().sigchld.si_pid }
    }
    pub unsafe fn si_uid(&self) -> uid_t {
        unsafe { self.sifields().sigchld.si_uid }
    }
    pub unsafe fn si_status(&self) -> c_int {
        unsafe { self.sifields().sigchld.si_status }
    }
    pub unsafe fn si_utime(&self) -> c_long {
        unsafe { self.sifields().sigchld.si_utime }
    }
    pub unsafe fn si_stime(&self) -> c_long {
        unsafe { self.sifields().sigchld.si_stime }
    }
}
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct sigset_t {
    pub(super) __val: [c_ulong; 1],
}
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct stat {
    pub st_dev: dev_t,
    pub st_ino: ino_t,
    pub st_mode: c_uint,
    pub st_nlink: nlink_t,
    pub st_uid: uid_t,
    pub st_gid: gid_t,
    pub st_rdev: dev_t,
    pub(super) __pad1: Padding<c_ulong>,
    pub st_size: off64_t,
    pub st_blksize: c_int,
    pub(super) __pad2: Padding<c_int>,
    pub st_blocks: c_long,
    pub st_atime: time_t,
    pub st_atime_nsec: c_long,
    pub st_mtime: time_t,
    pub st_mtime_nsec: c_long,
    pub st_ctime: time_t,
    pub st_ctime_nsec: c_long,
    pub(super) __unused4: Padding<c_uint>,
    pub(super) __unused5: Padding<c_uint>,
}
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct statvfs {
    pub f_bsize: c_ulong,
    pub f_frsize: c_ulong,
    pub f_blocks: fsblkcnt_t,
    pub f_bfree: fsblkcnt_t,
    pub f_bavail: fsblkcnt_t,
    pub f_files: fsfilcnt_t,
    pub f_ffree: fsfilcnt_t,
    pub f_favail: fsfilcnt_t,
    pub f_fsid: c_ulong,
    pub f_flag: c_ulong,
    pub f_namemax: c_ulong,
    pub(super) __f_reserved: Padding<[u32; 6]>,
}
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct termios {
    pub c_iflag: tcflag_t,
    pub c_oflag: tcflag_t,
    pub c_cflag: tcflag_t,
    pub c_lflag: tcflag_t,
    pub c_line: cc_t,
    pub c_cc: [cc_t; NCCS],
}
pub const AI_NUMERICHOST: c_int = 0x00000004;
pub const AI_PASSIVE: c_int = 0x00000001;
pub const EFD_CLOEXEC: c_int = O_CLOEXEC;
pub const EFD_NONBLOCK: c_int = O_NONBLOCK;
pub const FIONBIO: c_int = 0x5421;
pub const MAP_ANONYMOUS: c_int = 0x0020;
pub const NCCS: usize = 19;
pub const O_ACCMODE: c_int = 3;
pub const O_DIRECT: c_int = 0x10000;
pub const O_DIRECTORY: c_int = 0x4000;
pub const O_LARGEFILE: c_int = 0o400000;
pub const O_NDELAY: c_int = 0x800;
pub const O_NOFOLLOW: c_int = 0x8000;
pub const O_RSYNC: c_int = O_SYNC;
pub const O_SYNC: c_int = 0x101000;
pub const POSIX_SPAWN_CLOEXEC_DEFAULT: c_short = 256;
pub const POSIX_SPAWN_SETPGROUP: c_short = 2;
pub const POSIX_SPAWN_SETSIGDEF: c_short = 4;
pub const POSIX_SPAWN_SETSIGMASK: c_short = 8;
pub const RLIMIT_AS: c_int = 9;
pub const RLIMIT_CORE: c_int = 4;
pub const RLIMIT_CPU: c_int = 0;
pub const RLIMIT_DATA: c_int = 2;
pub const RLIMIT_FSIZE: c_int = 1;
pub const RLIMIT_LOCKS: c_int = 10;
pub const RLIMIT_MEMLOCK: c_int = 8;
pub const RLIMIT_MSGQUEUE: c_int = 12;
pub const RLIMIT_NICE: c_int = 13;
pub const RLIMIT_NOFILE: c_int = 7;
pub const RLIMIT_NPROC: c_int = 6;
pub const RLIMIT_RSS: c_int = 5;
pub const RLIMIT_RTPRIO: c_int = 14;
pub const RLIMIT_RTTIME: c_int = 15;
pub const RLIMIT_SIGPENDING: c_int = 11;
pub const RLIMIT_STACK: c_int = 3;
pub const RTLD_GLOBAL: c_int = 0x00100;
pub const RTLD_NOW: c_int = 2;
pub const SHUT_RD: c_int = 0;
pub const SHUT_RDWR: c_int = 2;
pub const SHUT_WR: c_int = 1;
pub const SIGIO: c_int = 29;
pub const SIG_BLOCK: c_int = 0x000000;
pub const SIG_UNBLOCK: c_int = 0x01;
pub const SOCK_CLOEXEC: c_int = O_CLOEXEC;
pub const SOCK_DGRAM: c_int = 2;
pub const SOCK_NONBLOCK: c_int = O_NONBLOCK;
pub const SOCK_STREAM: c_int = 1;
pub const SYS_accept: c_long = 202;
pub const SYS_accept4: c_long = 242;
pub const SYS_listen: c_long = 201;
pub const SYS_seccomp: c_long = 277;
pub const SYS_sendmmsg: c_long = 269;
pub const SYS_sendmsg: c_long = 211;
pub const SYS_sendto: c_long = 206;
pub const SYS_setpgid: c_long = 154;
pub const SYS_setsid: c_long = 157;
pub const SYS_socket: c_long = 198;
pub const TIOCGPTN: c_int = u32_cast_int(0x80045430);
pub const TIOCGWINSZ: c_int = 0x5413;
pub const TIOCSCTTY: c_int = 0x540E;
pub const TIOCSPTLCK: c_int = 0x40045431;
pub const TIOCSWINSZ: c_int = 0x5414;
pub const _SC_CLK_TCK: c_int = 0x0006;
pub const _SC_GETPW_R_SIZE_MAX: c_int = 0x0048;
pub const _SC_PAGESIZE: c_int = 0x0027;
pub const _SC_THREAD_STACK_MIN: c_int = 0x004c;
pub(super) const fn CMSG_ALIGN(len: usize) -> usize {
    (len + size_of::<usize>() - 1) & !(size_of::<usize>() - 1)
}
pub const fn _IO(ty: u32, nr: u32) -> Ioctl {
    _IOC(_IOC_NONE, ty, nr, 0)
}
pub(super) const fn _IOC(dir: u32, ty: u32, nr: u32, size: usize) -> Ioctl {
    if cfg!(debug_assertions) {
        if !(dir <= _IOC_DIRMASK) {
            ::core::panic!("assertion failed: dir <= _IOC_DIRMASK")
        }
    }
    if cfg!(debug_assertions) {
        if !(ty <= _IOC_TYPEMASK) {
            ::core::panic!("assertion failed: ty <= _IOC_TYPEMASK")
        }
    }
    if cfg!(debug_assertions) {
        if !(nr <= _IOC_NRMASK) {
            ::core::panic!("assertion failed: nr <= _IOC_NRMASK")
        }
    }
    if cfg!(debug_assertions) {
        if !(size <= (_IOC_SIZEMASK as usize)) {
            ::core::panic!("assertion failed: size <= (_IOC_SIZEMASK as usize)")
        }
    }
    ((dir << _IOC_DIRSHIFT)
        | (ty << _IOC_TYPESHIFT)
        | (nr << _IOC_NRSHIFT)
        | ((size as u32) << _IOC_SIZESHIFT)) as Ioctl
}
pub(super) const fn u32_cast_int(x: u32) -> c_int {
    x as i32
}
opaque_debug!(sifields);
unsafe extern "C" {
    pub fn __errno() -> *mut c_int;
    pub fn getentropy(buf: *mut c_void, buflen: size_t) -> c_int;
    pub fn getrlimit(resource: c_int, rlim: *mut rlimit) -> c_int;
    pub fn setrlimit(resource: c_int, rlim: *const rlimit) -> c_int;
}
