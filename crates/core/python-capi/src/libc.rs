use std::{
    cell::{Cell, OnceCell},
    ffi::{CStr, c_char, c_int, c_long, c_void},
    ptr::null_mut,
};

use nanocode_platform::Instant;

#[cfg(target_arch = "wasm32")]
#[unsafe(no_mangle)]
pub extern "C" fn pow(x: f64, y: f64) -> f64 {
    djs_libm::pow(x, y)
}

fn ascii(c: c_int) -> Option<u8> {
    u8::try_from(c).ok().filter(u8::is_ascii)
}

fn class(c: c_int, test: fn(&u8) -> bool) -> c_int {
    c_int::from(ascii(c).is_some_and(|byte| test(&byte)))
}

macro_rules! ctype_fns {
    ($($name:ident => $test:expr,)*) => {
        $(
            #[unsafe(no_mangle)]
            pub extern "C" fn $name(c: c_int) -> c_int {
                class(c, $test)
            }
        )*
    };
}

ctype_fns! {
    isalnum => u8::is_ascii_alphanumeric,
    isalpha => u8::is_ascii_alphabetic,
    iscntrl => u8::is_ascii_control,
    isdigit => u8::is_ascii_digit,
    isgraph => u8::is_ascii_graphic,
    islower => u8::is_ascii_lowercase,
    isupper => u8::is_ascii_uppercase,
    isprint => |byte| byte.is_ascii_graphic() || *byte == b' ',
    ispunct => u8::is_ascii_punctuation,
    isspace => |byte| byte.is_ascii_whitespace() || *byte == b'\x0b',
    isxdigit => u8::is_ascii_hexdigit,
}

#[unsafe(no_mangle)]
pub extern "C" fn tolower(c: c_int) -> c_int {
    ascii(c).map_or(c, |byte| c_int::from(byte.to_ascii_lowercase()))
}

#[unsafe(no_mangle)]
pub extern "C" fn toupper(c: c_int) -> c_int {
    ascii(c).map_or(c, |byte| c_int::from(byte.to_ascii_uppercase()))
}

thread_local! {
    static START: OnceCell<Instant> = const { OnceCell::new() };
    static ERRNO: Cell<c_int> = const { Cell::new(0) };
}

#[unsafe(no_mangle)]
pub extern "C" fn clock() -> i64 {
    START.with(|start| {
        i64::try_from(start.get_or_init(Instant::now).elapsed().as_micros()).unwrap_or(i64::MAX)
    })
}

#[repr(C)]
pub struct Timespec {
    seconds: i64,
    nanoseconds: c_long,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn clock_gettime(clock: c_int, out: *mut Timespec) -> c_int {
    let elapsed = match clock {
        0 => nanocode_platform::system_time()
            .duration_since(nanocode_platform::UNIX_EPOCH)
            .unwrap_or_default(),
        1 => START.with(|start| start.get_or_init(Instant::now).elapsed()),
        _ => {
            ERRNO.set(28);
            return -1;
        }
    };
    unsafe {
        *out = Timespec {
            seconds: i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX),
            nanoseconds: c_long::try_from(elapsed.subsec_nanos()).unwrap_or(0),
        };
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strcmp(left: *const c_char, right: *const c_char) -> c_int {
    unsafe { strncmp(left, right, usize::MAX) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strncmp(left: *const c_char, right: *const c_char, limit: usize) -> c_int {
    for at in 0..limit {
        let (a, b) = unsafe { (*left.add(at) as u8, *right.add(at) as u8) };
        if a != b || a == 0 {
            return c_int::from(a) - c_int::from(b);
        }
    }
    0
}

unsafe fn find_char(mut at: *const c_char, wanted: c_int, last: bool) -> *mut c_char {
    let wanted = wanted as u8;
    let mut found = null_mut();
    loop {
        let byte = unsafe { *at } as u8;
        if byte == wanted {
            found = at.cast_mut();
            if !last {
                return found;
            }
        }
        if byte == 0 {
            return found;
        }
        at = unsafe { at.add(1) };
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strchr(text: *const c_char, wanted: c_int) -> *mut c_char {
    unsafe { find_char(text, wanted, false) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strrchr(text: *const c_char, wanted: c_int) -> *mut c_char {
    unsafe { find_char(text, wanted, true) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strstr(haystack: *const c_char, needle: *const c_char) -> *mut c_char {
    let needle = unsafe { CStr::from_ptr(needle) }.to_bytes();
    if needle.is_empty() {
        return haystack.cast_mut();
    }
    unsafe { CStr::from_ptr(haystack) }
        .to_bytes()
        .windows(needle.len())
        .position(|window| window == needle)
        .map_or(null_mut(), |at| unsafe { haystack.add(at) }.cast_mut())
}

#[unsafe(no_mangle)]
pub extern "C" fn malloc(size: usize) -> *mut c_void {
    crate::heap::PyMem_RawMalloc(size)
}

#[unsafe(no_mangle)]
pub extern "C" fn calloc(count: usize, size: usize) -> *mut c_void {
    crate::heap::PyMem_RawCalloc(count, size)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn realloc(pointer: *mut c_void, size: usize) -> *mut c_void {
    unsafe { crate::heap::PyMem_RawRealloc(pointer, size) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn free(pointer: *mut c_void) {
    unsafe { crate::heap::PyMem_RawFree(pointer) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn strdup(text: *const c_char) -> *mut c_char {
    let length = unsafe { CStr::from_ptr(text) }.to_bytes_with_nul().len();
    let copy = malloc(length).cast::<c_char>();
    if !copy.is_null() {
        unsafe { copy.copy_from_nonoverlapping(text, length) };
    }
    copy
}

#[unsafe(no_mangle)]
pub extern "C" fn __errno_location() -> *mut c_int {
    ERRNO.with(Cell::as_ptr)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memchr(data: *const c_void, wanted: c_int, length: usize) -> *mut c_void {
    unsafe { std::slice::from_raw_parts(data.cast::<u8>(), length) }
        .iter()
        .position(|&byte| byte == wanted as u8)
        .map_or(null_mut(), |at| {
            unsafe { data.cast::<u8>().add(at) }.cast_mut().cast()
        })
}

#[unsafe(no_mangle)]
pub extern "C" fn abort() -> ! {
    panic!("abort() called from C or C++ code")
}

#[unsafe(no_mangle)]
pub extern "C" fn aligned_alloc(alignment: usize, size: usize) -> *mut c_void {
    if alignment > crate::heap::ALIGN {
        return null_mut();
    }
    malloc(size)
}
