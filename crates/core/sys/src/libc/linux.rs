use super::*;
pub use core::ffi::c_double;
pub type blkcnt_t = i64;
pub type canid_t = u32;
pub type dev_t = u64;
pub type idtype_t = c_uint;
pub type ino_t = u64;
pub type nfds_t = c_ulong;
pub type nl_item = c_int;
pub type off_t = i64;
pub type pthread_key_t = c_uint;
pub type speed_t = c_uint;
#[derive(Clone, Copy)]
#[repr(C)]
pub union __c_anonymous_sockaddr_can_can_addr {
    pub tp: __c_anonymous_sockaddr_can_tp,
    pub j1939: __c_anonymous_sockaddr_can_j1939,
}
#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub struct __c_anonymous_sockaddr_can_j1939 {
    pub name: u64,
    pub pgn: u32,
    pub addr: u8,
}
#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub struct __c_anonymous_sockaddr_can_tp {
    pub rx_id: canid_t,
    pub tx_id: canid_t,
}
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct posix_spawn_file_actions_t {
    pub(super) __allocated: c_int,
    pub(super) __used: c_int,
    pub(super) __actions: *mut c_int,
    pub(super) __pad: Padding<[c_int; 16]>,
}
#[derive(Clone, Copy, Debug)]
#[repr(C)]
#[allow(unpredictable_function_pointer_comparisons)]
pub struct sigaction {
    pub sa_sigaction: sighandler_t,
    pub sa_mask: sigset_t,
    pub sa_flags: c_int,
    pub sa_restorer: Option<extern "C" fn()>,
}
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct sockaddr_can {
    pub can_family: sa_family_t,
    pub can_ifindex: c_int,
    pub can_addr: __c_anonymous_sockaddr_can_can_addr,
}
impl Default for sockaddr_can {
    fn default() -> Self {
        Self {
            can_family: Default::default(),
            can_ifindex: Default::default(),
            can_addr: unsafe { mem::zeroed::<__c_anonymous_sockaddr_can_can_addr>() },
        }
    }
}
pub const ABDAY_1: nl_item = DATE_BASE;
pub const ABDAY_2: nl_item = DATE_BASE + 0x1;
pub const ABDAY_3: nl_item = DATE_BASE + 0x2;
pub const ABDAY_4: nl_item = DATE_BASE + 0x3;
pub const ABDAY_5: nl_item = DATE_BASE + 0x4;
pub const ABDAY_6: nl_item = DATE_BASE + 0x5;
pub const ABDAY_7: nl_item = DATE_BASE + 0x6;
pub const ABMON_1: nl_item = DATE_BASE + 0xE;
pub const ABMON_10: nl_item = DATE_BASE + 0x17;
pub const ABMON_11: nl_item = DATE_BASE + 0x18;
pub const ABMON_12: nl_item = DATE_BASE + 0x19;
pub const ABMON_2: nl_item = DATE_BASE + 0xF;
pub const ABMON_3: nl_item = DATE_BASE + 0x10;
pub const ABMON_4: nl_item = DATE_BASE + 0x11;
pub const ABMON_5: nl_item = DATE_BASE + 0x12;
pub const ABMON_6: nl_item = DATE_BASE + 0x13;
pub const ABMON_7: nl_item = DATE_BASE + 0x14;
pub const ABMON_8: nl_item = DATE_BASE + 0x15;
pub const ABMON_9: nl_item = DATE_BASE + 0x16;
pub const AI_NUMERICHOST: c_int = 0x0004;
pub const AI_PASSIVE: c_int = 0x0001;
pub const ALT_DIGITS: nl_item = DATE_BASE + 0x2F;
pub const AM_STR: nl_item = DATE_BASE + 0x26;
pub const AT_EACCESS: c_int = 0x200;
pub const CAN_BCM: c_int = 2;
pub const CAN_ISOTP: c_int = 6;
pub const CAN_J1939: c_int = 7;
pub const CAN_RAW: c_int = 1;
pub const CODESET: nl_item = 14;
pub const CRNCYSTR: nl_item = 0x4000F;
pub(super) const DATE_BASE: nl_item = 0x20000;
pub const DAY_1: nl_item = DATE_BASE + 0x7;
pub const DAY_2: nl_item = DATE_BASE + 0x8;
pub const DAY_3: nl_item = DATE_BASE + 0x9;
pub const DAY_4: nl_item = DATE_BASE + 0xA;
pub const DAY_5: nl_item = DATE_BASE + 0xB;
pub const DAY_6: nl_item = DATE_BASE + 0xC;
pub const DAY_7: nl_item = DATE_BASE + 0xD;
pub const D_FMT: nl_item = DATE_BASE + 0x29;
pub const D_T_FMT: nl_item = DATE_BASE + 0x28;
pub const EFD_CLOEXEC: c_int = 0x80000;
pub const EHWPOISON: c_int = 133;
pub const ERA: nl_item = DATE_BASE + 0x2C;
pub const ERA_D_FMT: nl_item = DATE_BASE + 0x2E;
pub const ERA_D_T_FMT: nl_item = DATE_BASE + 0x30;
pub const ERA_T_FMT: nl_item = DATE_BASE + 0x31;
pub const ERFKILL: c_int = 132;
pub const FIONBIO: Ioctl = 0x5421;
pub const ITIMER_PROF: c_int = 2;
pub const ITIMER_REAL: c_int = 0;
pub const ITIMER_VIRTUAL: c_int = 1;
pub const MON_1: nl_item = DATE_BASE + 0x1A;
pub const MON_10: nl_item = DATE_BASE + 0x23;
pub const MON_11: nl_item = DATE_BASE + 0x24;
pub const MON_12: nl_item = DATE_BASE + 0x25;
pub const MON_2: nl_item = DATE_BASE + 0x1B;
pub const MON_3: nl_item = DATE_BASE + 0x1C;
pub const MON_4: nl_item = DATE_BASE + 0x1D;
pub const MON_5: nl_item = DATE_BASE + 0x1E;
pub const MON_6: nl_item = DATE_BASE + 0x1F;
pub const MON_7: nl_item = DATE_BASE + 0x20;
pub const MON_8: nl_item = DATE_BASE + 0x21;
pub const MON_9: nl_item = DATE_BASE + 0x22;
pub const NCCS: usize = 32;
pub const NOEXPR: nl_item = 0x50001;
pub const O_RSYNC: c_int = 1052672;
pub const O_SYNC: c_int = 1052672;
pub const PM_STR: nl_item = DATE_BASE + 0x27;
pub const POSIX_SPAWN_SETPGROUP: c_int = 0x02;
pub const POSIX_SPAWN_SETSIGDEF: c_int = 0x04;
pub const POSIX_SPAWN_SETSIGMASK: c_int = 0x08;
pub const RADIXCHAR: nl_item = 0x10000;
pub const RTLD_GLOBAL: c_int = 0x100;
pub const RTLD_NOW: c_int = 0x2;
pub const THOUSEP: nl_item = 0x10001;
pub const TIOCGPTN: Ioctl = u32_cast_ioctl(0x80045430);
pub const TIOCGWINSZ: Ioctl = 0x5413;
pub const TIOCSCTTY: Ioctl = 0x540E;
pub const TIOCSPTLCK: Ioctl = 0x40045431;
pub const TIOCSWINSZ: Ioctl = 0x5414;
pub const T_FMT: nl_item = DATE_BASE + 0x2A;
pub const T_FMT_AMPM: nl_item = DATE_BASE + 0x2B;
pub const YESEXPR: nl_item = 0x50000;
pub const _CS_PATH: c_int = 0;
pub const _SC_CLK_TCK: c_int = 2;
pub const _SC_GETPW_R_SIZE_MAX: c_int = 70;
pub const _SC_PAGESIZE: c_int = 30;
pub const _SC_THREAD_STACK_MIN: c_int = 75;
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
pub(super) const fn u32_cast_ioctl(x: u32) -> Ioctl {
    x as Ioctl
}
opaque_debug!(__c_anonymous_sockaddr_can_can_addr);
unsafe extern "C" {
    pub fn __errno_location() -> *mut c_int;
    pub fn confstr(name: c_int, buf: *mut c_char, len: size_t) -> size_t;
    pub fn getloadavg(loadavg: *mut c_double, nelem: c_int) -> c_int;
    pub fn nl_langinfo(item: nl_item) -> *mut c_char;
    pub fn posix_spawn(
        pid: *mut pid_t,
        path: *const c_char,
        file_actions: *const posix_spawn_file_actions_t,
        attrp: *const posix_spawnattr_t,
        argv: *const *mut c_char,
        envp: *const *mut c_char,
    ) -> c_int;
    pub fn posix_spawn_file_actions_addchdir_np(
        actions: *mut posix_spawn_file_actions_t,
        path: *const c_char,
    ) -> c_int;
    pub fn posix_spawn_file_actions_adddup2(
        actions: *mut posix_spawn_file_actions_t,
        fd: c_int,
        newfd: c_int,
    ) -> c_int;
    pub fn posix_spawn_file_actions_destroy(actions: *mut posix_spawn_file_actions_t) -> c_int;
    pub fn posix_spawn_file_actions_init(actions: *mut posix_spawn_file_actions_t) -> c_int;
    pub fn posix_spawnattr_destroy(attr: *mut posix_spawnattr_t) -> c_int;
    pub fn posix_spawnattr_init(attr: *mut posix_spawnattr_t) -> c_int;
    pub fn posix_spawnattr_setflags(attr: *mut posix_spawnattr_t, flags: c_short) -> c_int;
    pub fn posix_spawnattr_setpgroup(attr: *mut posix_spawnattr_t, flags: pid_t) -> c_int;
    pub fn posix_spawnattr_setsigdefault(
        attr: *mut posix_spawnattr_t,
        default: *const sigset_t,
    ) -> c_int;
    pub fn posix_spawnattr_setsigmask(
        attr: *mut posix_spawnattr_t,
        default: *const sigset_t,
    ) -> c_int;
}
