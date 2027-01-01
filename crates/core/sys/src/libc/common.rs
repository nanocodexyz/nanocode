use super::*;

pub const E2BIG: c_int = 7;
pub const EACCES: c_int = 13;
pub const EBADF: c_int = 9;
pub const EBUSY: c_int = 16;
pub const ECHILD: c_int = 10;
pub const EDOM: c_int = 33;
pub const EEXIST: c_int = 17;
pub const EFAULT: c_int = 14;
pub const EFBIG: c_int = 27;
pub const EINTR: c_int = 4;
pub const EINVAL: c_int = 22;
pub const EIO: c_int = 5;
pub const EISDIR: c_int = 21;
pub const EMFILE: c_int = 24;
pub const EMLINK: c_int = 31;
pub const ENFILE: c_int = 23;
pub const ENODEV: c_int = 19;
pub const ENOENT: c_int = 2;
pub const ENOEXEC: c_int = 8;
pub const ENOMEM: c_int = 12;
pub const ENOSPC: c_int = 28;
pub const ENOTDIR: c_int = 20;
pub const ENOTTY: c_int = 25;
pub const ENXIO: c_int = 6;
pub const EPERM: c_int = 1;
pub const EPIPE: c_int = 32;
pub const ERANGE: c_int = 34;
pub const EROFS: c_int = 30;
pub const ESPIPE: c_int = 29;
pub const ESRCH: c_int = 3;
pub const EXDEV: c_int = 18;
pub const SEEK_CUR: c_int = 1;
pub const SEEK_END: c_int = 2;
pub const SEEK_SET: c_int = 0;
pub const SIGFPE: c_int = 8;
pub const SIGILL: c_int = 4;
pub const SIGINT: c_int = 2;
pub const SIGSEGV: c_int = 11;
pub const SIGTERM: c_int = 15;
pub type intptr_t = isize;
pub type size_t = usize;
pub type uintptr_t = usize;

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct FILE {
    pub(super) _data: (),
    pub(super) _marker: ::core::marker::PhantomData<(*mut u8, ::core::marker::PhantomPinned)>,
}

#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
pub struct timespec {
    pub tv_sec: time_t,
    pub tv_nsec: c_long,
}

unsafe extern "C" {
    pub fn _exit(status: c_int) -> !;
    pub fn abort() -> !;
    pub fn access(path: *const c_char, amode: c_int) -> c_int;
    pub fn atexit(cb: extern "C" fn()) -> c_int;
    pub fn chdir(dir: *const c_char) -> c_int;
    pub fn dup(fd: c_int) -> c_int;
    pub fn dup2(src: c_int, dst: c_int) -> c_int;
    pub fn exit(status: c_int) -> !;
    pub fn fclose(file: *mut FILE) -> c_int;
    pub fn fdopen(fd: c_int, mode: *const c_char) -> *mut FILE;
    pub fn isatty(fd: c_int) -> c_int;
    pub fn memmove(dest: *mut c_void, src: *const c_void, n: size_t) -> *mut c_void;
    pub fn memset(dest: *mut c_void, c: c_int, n: size_t) -> *mut c_void;
    pub fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
    pub fn raise(signum: c_int) -> c_int;
    pub fn rename(oldname: *const c_char, newname: *const c_char) -> c_int;
    pub fn setlocale(category: c_int, locale: *const c_char) -> *mut c_char;
    pub fn signal(signum: c_int, handler: sighandler_t) -> sighandler_t;
    pub fn strcoll(cs: *const c_char, ct: *const c_char) -> c_int;
    pub fn strerror(n: c_int) -> *mut c_char;
    pub fn strxfrm(s: *mut c_char, ct: *const c_char, n: size_t) -> size_t;
}
