use std::{
    ffi::{CStr, c_char, c_int, c_long, c_ulong, c_void},
    ptr::null_mut,
    slice,
    sync::atomic::{AtomicU8, Ordering},
};

use nanocode_numeric::{Complex64, Sign};
use rustpython_vm::{
    AsObject, Py, PyObject, PyObjectRef, PyPayload, PyRef, PyResult, VirtualMachine,
    builtins::{
        PyBaseException, PyCapsule, PyDict, PyFrozenSet, PySequenceIterator, PyStr, PyTuple, PyType,
    },
    common::{hash::hash_float, wtf8::Wtf8Buf},
    function::{FuncArgs, KwArgs},
};

use crate::{
    abi::*,
    bridge::{arg, guard, new_ref, object, size, status, text, truth},
    heap,
};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CComplex {
    real: f64,
    imag: f64,
}

fn complex(vm: &VirtualMachine, value: &PyObjectRef) -> PyResult<Complex64> {
    if let Some((value, _)) = value.try_complex(vm)? {
        return Ok(value);
    }
    Ok(Complex64::new(value.try_float(vm)?.to_f64(), 0.0))
}

#[unsafe(no_mangle)]
pub extern "C" fn PyComplex_FromDoubles(real: f64, imag: f64) -> *mut Object {
    object(|vm| Ok(vm.ctx.new_complex(Complex64::new(real, imag)).into()))
}

#[unsafe(no_mangle)]
pub extern "C" fn PyComplex_FromCComplex(value: CComplex) -> *mut Object {
    PyComplex_FromDoubles(value.real, value.imag)
}

#[unsafe(no_mangle)]
pub extern "C" fn PyComplex_AsCComplex(pointer: *mut Object) -> CComplex {
    guard(
        CComplex {
            real: -1.0,
            imag: 0.0,
        },
        |vm| {
            let value = complex(vm, &arg(vm, pointer)?)?;
            Ok(CComplex {
                real: value.re,
                imag: value.im,
            })
        },
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn PyComplex_RealAsDouble(pointer: *mut Object) -> f64 {
    guard(-1.0, |vm| Ok(complex(vm, &arg(vm, pointer)?)?.re))
}

#[unsafe(no_mangle)]
pub extern "C" fn PyComplex_ImagAsDouble(pointer: *mut Object) -> f64 {
    guard(-1.0, |vm| Ok(complex(vm, &arg(vm, pointer)?)?.im))
}

#[unsafe(no_mangle)]
pub extern "C" fn PyCapsule_SetName(pointer: *mut Object, name: *const c_char) -> c_int {
    status(|vm| {
        let capsule = arg(vm, pointer)?;
        let capsule = capsule.downcast_ref::<PyCapsule>().ok_or_else(|| {
            vm.new_value_error("PyCapsule_SetName called with invalid PyCapsule object".to_owned())
        })?;
        capsule.set_name((!name.is_null()).then(|| unsafe { CStr::from_ptr(name) }));
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyContextVar_New(name: *const c_char, default: *mut Object) -> *mut Object {
    object(|vm| {
        let class = vm.import("_contextvars", 0)?.get_attr("ContextVar", vm)?;
        let name = vm.ctx.new_str(text(name).unwrap_or_default());
        if default.is_null() {
            class.call((name,), vm)
        } else {
            let kwargs = KwArgs::new(
                [("default".into(), arg(vm, default)?)]
                    .into_iter()
                    .collect(),
            );
            class.call(FuncArgs::new(vec![name.into()], kwargs), vm)
        }
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyContextVar_Get(
    var: *mut Object,
    default: *mut Object,
    value: *mut *mut Object,
) -> c_int {
    unsafe { *value = null_mut() };
    guard(-1, |vm| {
        let var = arg(vm, var)?;
        let found = if default.is_null() {
            match vm.call_method(&var, "get", ()) {
                Ok(found) => Some(found),
                Err(error) if error.fast_isinstance(vm.ctx.exceptions.lookup_error) => None,
                Err(error) => return Err(error),
            }
        } else {
            Some(vm.call_method(&var, "get", (arg(vm, default)?,))?)
        };
        if let Some(found) = found {
            unsafe { *value = new_ref(vm, &found) };
        }
        Ok(0)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyContextVar_Set(var: *mut Object, value: *mut Object) -> *mut Object {
    object(|vm| vm.call_method(&*arg(vm, var)?, "set", (arg(vm, value)?,)))
}

macro_rules! type_call_1 {
    ($($name:ident => $field:ident,)*) => {
        $(
            #[unsafe(no_mangle)]
            pub extern "C" fn $name(pointer: *mut Object) -> *mut Object {
                object(|vm| vm.ctx.types.$field.as_object().call((arg(vm, pointer)?,), vm))
            }
        )*
    };
}

type_call_1! {
    PyDictProxy_New => mappingproxy_type,
    PyFloat_FromString => float_type,
    PyStaticMethod_New => staticmethod_type,
    PyClassMethod_New => classmethod_type,
}

fn dict(vm: &VirtualMachine, pointer: *mut Object) -> PyResult<PyRef<PyDict>> {
    arg(vm, pointer)?
        .downcast::<PyDict>()
        .map_err(|_| vm.new_system_error("bad argument to internal function".to_owned()))
}

fn key(vm: &VirtualMachine, name: *const c_char) -> PyResult<PyObjectRef> {
    let name = unsafe { CStr::from_ptr(name) }
        .to_str()
        .map_err(|_| vm.new_value_error("key is not UTF-8".to_owned()))?;
    Ok(vm.ctx.new_str(name).into())
}

#[unsafe(no_mangle)]
pub extern "C" fn PyDict_ContainsString(pointer: *mut Object, name: *const c_char) -> c_int {
    truth(|vm| Ok(dict(vm, pointer)?.contains_key(&*key(vm, name)?, vm)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_GetItemStringRef(
    pointer: *mut Object,
    name: *const c_char,
    result: *mut *mut Object,
) -> c_int {
    unsafe { *result = null_mut() };
    guard(-1, |vm| {
        Ok(
            match dict(vm, pointer)?.get_item_opt(&*key(vm, name)?, vm)? {
                Some(value) => {
                    unsafe { *result = new_ref(vm, &value) };
                    1
                }
                None => 0,
            },
        )
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyDict_SetDefaultRef(
    pointer: *mut Object,
    key: *mut Object,
    default: *mut Object,
    result: *mut *mut Object,
) -> c_int {
    if !result.is_null() {
        unsafe { *result = null_mut() };
    }
    guard(-1, |vm| {
        let target = dict(vm, pointer)?;
        let key = arg(vm, key)?;
        let (value, present) = match target.get_item_opt(&*key, vm)? {
            Some(value) => (value, 1),
            None => {
                let value = arg(vm, default)?;
                target.set_item(&*key, value.clone(), vm)?;
                crate::api::dict_changed(pointer, &target);
                (value, 0)
            }
        };
        if !result.is_null() {
            unsafe { *result = new_ref(vm, &value) };
        }
        Ok(present)
    })
}

#[cfg(target_family = "wasm")]
fn errno() -> c_int {
    unsafe extern "C" {
        fn __errno_location() -> *mut c_int;
    }
    unsafe { *__errno_location() }
}

#[cfg(not(target_family = "wasm"))]
fn errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

#[unsafe(no_mangle)]
pub extern "C" fn PyErr_SetFromErrno(ty: *mut Object) -> *mut Object {
    let code = errno();
    guard(null_mut(), |vm| {
        let ty = arg(vm, ty)?;
        let raw = std::io::Error::from_raw_os_error(code).to_string();
        let message = raw.split(" (os error").next().unwrap_or(&raw).to_owned();
        let error = ty
            .call((code, message), vm)?
            .downcast::<PyBaseException>()
            .map_err(|_| {
                vm.new_type_error("exceptions must derive from BaseException".to_owned())
            })?;
        Err(error)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyInterpreterState_Main() -> *mut c_void {
    crate::api::PyInterpreterState_Get()
}

#[unsafe(no_mangle)]
pub extern "C" fn PyLong_FromVoidPtr(pointer: *mut c_void) -> *mut Object {
    object(|vm| Ok(vm.ctx.new_int(pointer as usize).into()))
}

#[unsafe(no_mangle)]
pub extern "C" fn PyLong_AsVoidPtr(pointer: *mut Object) -> *mut c_void {
    guard(null_mut(), |vm| {
        let value = arg(vm, pointer)?.try_int(vm)?;
        let bigint = value.as_bigint();
        let address = usize::try_from(bigint).or_else(|_| {
            isize::try_from(bigint).map(|v| v as usize).map_err(|_| {
                vm.new_overflow_error("Python int too large to convert to C pointer".to_owned())
            })
        })?;
        Ok(address as *mut c_void)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMutex_Lock(mutex: *mut u8) {
    let mutex = unsafe { AtomicU8::from_ptr(mutex) };
    while mutex
        .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        std::hint::spin_loop();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyMutex_Unlock(mutex: *mut u8) {
    unsafe { AtomicU8::from_ptr(mutex) }.store(0, Ordering::Release);
}

macro_rules! unary_numbers {
    ($($name:ident => $method:ident),* $(,)?) => {
        $(
            #[unsafe(no_mangle)]
            pub extern "C" fn $name(a: *mut Object) -> *mut Object {
                object(|vm| vm.$method(&*arg(vm, a)?))
            }
        )*
    };
}

unary_numbers! {
    PyNumber_Absolute => _abs,
    PyNumber_Invert => _invert,
    PyNumber_Negative => _neg,
    PyNumber_Positive => _pos,
}

macro_rules! binary_ops {
    ($($name:ident => $method:ident),* $(,)?) => {
        $(
            #[unsafe(no_mangle)]
            pub extern "C" fn $name(a: *mut Object, b: *mut Object) -> *mut Object {
                object(|vm| vm.$method(&*arg(vm, a)?, &*arg(vm, b)?))
            }
        )*
    };
}

binary_ops! {
    PyNumber_Divmod => _divmod,
    PySequence_Concat => _add,
    PySequence_InPlaceConcat => _iadd,
}

#[unsafe(no_mangle)]
pub extern "C" fn PyNumber_Power(a: *mut Object, b: *mut Object, c: *mut Object) -> *mut Object {
    object(|vm| vm._pow(&*arg(vm, a)?, &*arg(vm, b)?, &*arg(vm, c)?))
}

#[unsafe(no_mangle)]
pub extern "C" fn PyNumber_InPlacePower(
    a: *mut Object,
    b: *mut Object,
    c: *mut Object,
) -> *mut Object {
    object(|vm| vm._ipow(&*arg(vm, a)?, &*arg(vm, b)?, &*arg(vm, c)?))
}

#[unsafe(no_mangle)]
pub extern "C" fn PySequence_InPlaceRepeat(a: *mut Object, count: isize) -> *mut Object {
    object(|vm| vm._imul(&*arg(vm, a)?, vm.ctx.new_int(count).as_object()))
}

#[unsafe(no_mangle)]
pub extern "C" fn PySeqIter_New(sequence: *mut Object) -> *mut Object {
    object(|vm| {
        Ok(PySequenceIterator::new(arg(vm, sequence)?, vm)?
            .into_ref(&vm.ctx)
            .into())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyObject_LengthHint(pointer: *mut Object, default: isize) -> isize {
    guard(-1, |vm| {
        vm.import("operator", 0)?
            .get_attr("length_hint", vm)?
            .call((arg(vm, pointer)?, default), vm)?
            .try_int(vm)?
            .try_to_primitive(vm)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyObject_AsFileDescriptor(pointer: *mut Object) -> c_int {
    guard(-1, |vm| {
        let value = arg(vm, pointer)?;
        let fd = if value.fast_isinstance(vm.ctx.types.int_type) {
            value
        } else {
            vm.call_method(&value, "fileno", ()).map_err(|_| {
                vm.new_type_error("argument must be an int, or have a fileno() method.".to_owned())
            })?
        };
        let fd = fd.try_int(vm)?.try_to_primitive::<c_int>(vm)?;
        if fd < 0 {
            return Err(vm.new_value_error(format!(
                "file descriptor cannot be a negative integer ({fd})"
            )));
        }
        Ok(fd)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyObject_Print(pointer: *mut Object, file: *mut c_void, flags: c_int) -> c_int {
    unsafe extern "C" {
        fn fwrite(data: *const c_void, size: usize, count: usize, file: *mut c_void) -> usize;
    }
    status(|vm| {
        let text = if pointer.is_null() {
            "<nil>".to_owned()
        } else {
            let value = arg(vm, pointer)?;
            if flags & 1 != 0 {
                value.str(vm)?
            } else {
                value.repr(vm)?
            }
            .to_string_lossy()
            .into_owned()
        };
        unsafe { fwrite(text.as_ptr().cast(), 1, text.len(), file) };
        Ok(())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyTraceMalloc_Track(_domain: u32, _pointer: usize, _size: usize) -> c_int {
    -2
}

#[unsafe(no_mangle)]
pub extern "C" fn PyTraceMalloc_Untrack(_domain: u32, _pointer: usize) -> c_int {
    -2
}

fn code_points(vm: &VirtualMachine, pointer: *mut Object) -> PyResult<Vec<u32>> {
    let text = arg(vm, pointer)?
        .downcast::<PyStr>()
        .map_err(|_| vm.new_type_error("bad argument type for built-in operation".to_owned()))?;
    Ok(text.as_wtf8().code_points().map(|p| p.to_u32()).collect())
}

#[unsafe(no_mangle)]
pub extern "C" fn PyUnicode_AsLatin1String(pointer: *mut Object) -> *mut Object {
    object(|vm| vm.call_method(&*arg(vm, pointer)?, "encode", ("latin-1",)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicode_AsUCS4(
    pointer: *mut Object,
    buffer: *mut u32,
    length: isize,
    copy_null: c_int,
) -> *mut u32 {
    guard(null_mut(), |vm| {
        let points = code_points(vm, pointer)?;
        let needed = points.len() + usize::from(copy_null != 0);
        if usize::try_from(length).ok().is_none_or(|len| len < needed) {
            return Err(vm.new_system_error("string is longer than the buffer".to_owned()));
        }
        unsafe {
            std::ptr::copy_nonoverlapping(points.as_ptr(), buffer, points.len());
            if copy_null != 0 {
                *buffer.add(points.len()) = 0;
            }
        }
        Ok(buffer)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyUnicode_AsUCS4Copy(pointer: *mut Object) -> *mut u32 {
    guard(null_mut(), |vm| {
        let points = code_points(vm, pointer)?;
        let buffer = heap::allocate((points.len() + 1) * 4, false).cast::<u32>();
        if buffer.is_null() {
            return Err(vm.new_memory_error(String::new()));
        }
        unsafe {
            std::ptr::copy_nonoverlapping(points.as_ptr(), buffer, points.len());
            *buffer.add(points.len()) = 0;
        }
        Ok(buffer)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyUnicode_FromEncodedObject(
    pointer: *mut Object,
    encoding: *const c_char,
    errors: *const c_char,
) -> *mut Object {
    object(|vm| {
        let value = arg(vm, pointer)?;
        if value.fast_isinstance(vm.ctx.types.str_type) {
            return Err(vm.new_type_error("decoding str is not supported".to_owned()));
        }
        vm.call_method(
            &value,
            "decode",
            (
                text(encoding).unwrap_or("utf-8"),
                text(errors).unwrap_or("strict"),
            ),
        )
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyUnicode_Replace(
    pointer: *mut Object,
    old: *mut Object,
    new: *mut Object,
    count: isize,
) -> *mut Object {
    object(|vm| {
        vm.call_method(
            &*arg(vm, pointer)?,
            "replace",
            (arg(vm, old)?, arg(vm, new)?, count),
        )
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyUnicode_Tailmatch(
    pointer: *mut Object,
    substring: *mut Object,
    start: isize,
    end: isize,
    direction: c_int,
) -> isize {
    guard(-1, |vm| {
        let method = if direction > 0 {
            "endswith"
        } else {
            "startswith"
        };
        let found = vm.call_method(
            &*arg(vm, pointer)?,
            method,
            (arg(vm, substring)?, start, end),
        )?;
        Ok(isize::from(found.try_to_bool(vm)?))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn _PyLong_Sign(pointer: *mut Object) -> c_int {
    guard(0, |vm| {
        Ok(match arg(vm, pointer)?.try_int(vm)?.as_bigint().sign() {
            Sign::Minus => -1,
            Sign::NoSign => 0,
            Sign::Plus => 1,
        })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn _PyUnicode_IsWhitespace(point: u32) -> c_int {
    c_int::from(
        matches!(point, 0x1c..=0x1f) || char::from_u32(point).is_some_and(char::is_whitespace),
    )
}

const fn ascii_whitespace() -> [u8; 128] {
    let mut table = [0; 128];
    let spaces = [0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x1c, 0x1d, 0x1e, 0x1f, 0x20];
    let mut at = 0;
    while at < spaces.len() {
        table[spaces[at]] = 1;
        at += 1;
    }
    table
}

#[unsafe(no_mangle)]
pub static _Py_ascii_whitespace: [u8; 128] = ascii_whitespace();

#[unsafe(no_mangle)]
pub extern "C" fn _Py_HashDouble(pointer: *mut Object, value: f64) -> isize {
    hash_float(value).map_or_else(|| unsafe { hash_identity(pointer) }, |hash| hash as isize)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyOS_string_to_double(
    start: *const c_char,
    end: *mut *mut c_char,
    overflow: *mut Object,
) -> f64 {
    let bytes = unsafe { CStr::from_ptr(start) }.to_bytes();
    let (value, used) = float_prefix(bytes);
    guard(-1.0, |vm| {
        if used == 0 || (end.is_null() && used != bytes.len()) {
            if !end.is_null() {
                unsafe { *end = start.cast_mut() };
            }
            return Err(vm.new_value_error(format!(
                "could not convert string to float: '{}'",
                String::from_utf8_lossy(bytes)
            )));
        }
        if !end.is_null() {
            unsafe { *end = start.add(used).cast_mut() };
        }
        if value.is_infinite() && !overflow.is_null() {
            let text = String::from_utf8_lossy(&bytes[..used]).to_ascii_lowercase();
            if !text.contains("inf") {
                let error = arg(vm, overflow)?
                    .call(
                        (format!("value too large to convert to float: '{text}'"),),
                        vm,
                    )?
                    .downcast::<PyBaseException>()
                    .map_err(|_| vm.new_type_error("bad exception type".to_owned()))?;
                return Err(error);
            }
        }
        Ok(value)
    })
}

fn integer_prefix(start: *const c_char, end: *mut *mut c_char, base: c_int) -> (bool, u128, bool) {
    let text = unsafe { CStr::from_ptr(start) }.to_bytes();
    let mut at = text.iter().take_while(|b| b.is_ascii_whitespace()).count();
    let negative = text.get(at) == Some(&b'-');
    if matches!(text.get(at), Some(b'-' | b'+')) {
        at += 1;
    }
    let mut base = base as u32;
    if text.get(at) == Some(&b'0')
        && let Some(radix) = match text.get(at + 1) {
            Some(b'x' | b'X') => Some(16),
            Some(b'o' | b'O') => Some(8),
            Some(b'b' | b'B') => Some(2),
            _ => None,
        }
    {
        if base == 0 || base == radix {
            base = radix;
            at += 2;
        }
    } else if base == 0 {
        base = if text.get(at) == Some(&b'0') { 8 } else { 10 };
    }
    let begin = at;
    let mut value: u128 = 0;
    let mut overflow = false;
    while let Some(digit) = text.get(at).and_then(|&byte| (byte as char).to_digit(base)) {
        match value
            .checked_mul(u128::from(base))
            .and_then(|v| v.checked_add(u128::from(digit)))
        {
            Some(next) => value = next,
            None => overflow = true,
        }
        at += 1;
    }
    let used = if at == begin { 0 } else { at };
    if !end.is_null() {
        unsafe { *end = start.add(used).cast_mut() };
    }
    if used == 0 {
        return (false, 0, false);
    }
    (negative, value, overflow)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyOS_strtoul(
    start: *const c_char,
    end: *mut *mut c_char,
    base: c_int,
) -> c_ulong {
    let (negative, value, overflow) = integer_prefix(start, end, base);
    if overflow || value > u128::from(c_ulong::MAX) {
        return c_ulong::MAX;
    }
    let value = value as c_ulong;
    if negative {
        value.wrapping_neg()
    } else {
        value
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyOS_strtol(
    start: *const c_char,
    end: *mut *mut c_char,
    base: c_int,
) -> c_long {
    let (negative, value, overflow) = integer_prefix(start, end, base);
    let limit = c_long::MAX as u128 + u128::from(negative);
    if overflow || value > limit {
        return if negative { c_long::MIN } else { c_long::MAX };
    }
    if negative {
        (value as i128).wrapping_neg() as c_long
    } else {
        value as c_long
    }
}

fn float_prefix(text: &[u8]) -> (f64, usize) {
    let at = usize::from(matches!(text.first(), Some(b'+' | b'-')));
    let sign = if text.first() == Some(&b'-') {
        -1.0
    } else {
        1.0
    };
    let rest = text[at..].to_ascii_lowercase();
    for (name, value) in [
        ("infinity", f64::INFINITY),
        ("inf", f64::INFINITY),
        ("nan", f64::NAN),
    ] {
        if rest.starts_with(name.as_bytes()) {
            return (sign * value, at + name.len());
        }
    }
    crate::dconv::parse_decimal_float(text, at, 0.0)
}

fn string_test(point: u32, method: &str) -> c_int {
    let Some(value) = char::from_u32(point) else {
        return 0;
    };
    guard(0, |vm| {
        let found = vm.call_method(vm.ctx.new_str(value.to_string()).as_object(), method, ())?;
        Ok(c_int::from(found.try_to_bool(vm)?))
    })
}

macro_rules! unicode_tests {
    (char { $($cname:ident => $cfn:expr,)* } str { $($sname:ident => $smethod:literal,)* }) => {
        $(
            #[unsafe(no_mangle)]
            pub extern "C" fn $cname(point: u32) -> c_int {
                c_int::from(char::from_u32(point).is_some_and($cfn))
            }
        )*
        $(
            #[unsafe(no_mangle)]
            pub extern "C" fn $sname(point: u32) -> c_int {
                string_test(point, $smethod)
            }
        )*
    };
}

unicode_tests! {
    char {
        _PyUnicode_IsAlpha => char::is_alphabetic,
        _PyUnicode_IsLowercase => char::is_lowercase,
        _PyUnicode_IsUppercase => char::is_uppercase,
    }
    str {
        _PyUnicode_IsTitlecase => "istitle",
        _PyUnicode_IsDecimalDigit => "isdecimal",
        _PyUnicode_IsDigit => "isdigit",
        _PyUnicode_IsNumeric => "isnumeric",
    }
}

fn construct(
    pick: fn(&VirtualMachine) -> &'static Py<PyType>,
    subtype: *mut Type,
    args: *mut Object,
    kwargs: *mut Object,
) -> *mut Object {
    object(|vm| call_new(vm, pick(vm).as_object(), subtype, args, kwargs))
}

pub unsafe extern "C" fn new_datetime(
    subtype: *mut Type,
    args: *mut Object,
    kwargs: *mut Object,
) -> *mut Object {
    guard(null_mut(), |vm| {
        let class = crate::types::c_type(vm, subtype)?;
        let base = class
            .mro_map_collect(|base| base.to_owned())
            .into_iter()
            .find(|base| crate::bridge::datetime_base(vm, base))
            .ok_or_else(|| vm.new_type_error("no datetime base for tp_new".to_owned()))?;
        let new = base
            .get_direct_attr(vm.ctx.intern_str("__new__"))
            .ok_or_else(|| vm.new_type_error("datetime base without __new__".to_owned()))?;
        let instance = call_new(vm, &new, subtype, args, kwargs)?;
        if !instance.class().is(&class) {
            return Ok(new_ref(vm, &instance));
        }
        crate::bridge::datetime_instance(vm, &instance, subtype)
    })
}

fn call_new(
    vm: &VirtualMachine,
    class: &PyObject,
    subtype: *mut Type,
    args: *mut Object,
    kwargs: *mut Object,
) -> PyResult {
    let subtype = crate::types::c_type(vm, subtype)?;
    let mut positional: Vec<PyObjectRef> = Vec::new();
    if !args.is_null() {
        positional.extend(
            arg(vm, args)?
                .downcast::<PyTuple>()
                .map_err(|_| vm.new_type_error("tp_new arguments must be a tuple".to_owned()))?
                .iter()
                .cloned(),
        );
    }
    let mut keywords = KwArgs::default();
    if !kwargs.is_null() {
        let kwargs = arg(vm, kwargs)?
            .downcast::<PyDict>()
            .map_err(|_| vm.new_type_error("tp_new keywords must be a dict".to_owned()))?;
        keywords = kwargs
            .into_iter()
            .map(|(k, v)| Ok((k.str(vm)?.to_string(), v)))
            .collect::<PyResult<Vec<_>>>()?
            .into_iter()
            .collect();
    }
    if let Some(class) = class.downcast_ref::<PyType>() {
        return class.call_tp_new(subtype, FuncArgs::new(positional, keywords), vm);
    }
    positional.insert(0, subtype.into());
    let new = class
        .get_attr("__func__", vm)
        .unwrap_or_else(|_| class.to_owned());
    new.call(FuncArgs::new(positional, keywords), vm)
}

macro_rules! constructors {
    ($($name:ident => $field:ident),* $(,)?) => {
        $(
            pub unsafe extern "C" fn $name(
                subtype: *mut Type,
                args: *mut Object,
                kwargs: *mut Object,
            ) -> *mut Object {
                construct(|vm| vm.ctx.types.$field, subtype, args, kwargs)
            }
        )*
    };
}

constructors! {
    new_str => str_type,
    new_bytes => bytes_type,
    new_float => float_type,
    new_int => int_type,
    new_complex => complex_type,
    new_tuple => tuple_type,
}

macro_rules! unbound_slots {
    ($($name:ident => $field:ident . $method:literal),* $(,)?) => {
        $(
            pub unsafe extern "C" fn $name(pointer: *mut Object) -> *mut Object {
                object(|vm| {
                    vm.ctx
                        .types
                        .$field
                        .as_object()
                        .get_attr($method, vm)?
                        .call((arg(vm, pointer)?,), vm)
                })
            }
        )*
    };
}

unbound_slots! {
    repr_str => str_type."__repr__",
    str_str => str_type."__str__",
    repr_bytes => bytes_type."__repr__",
    str_bytes => bytes_type."__str__",
}

pub unsafe extern "C" fn hash_identity(pointer: *mut Object) -> isize {
    let address = pointer as usize;
    (address >> 4 | address << (usize::BITS - 4)) as isize
}

pub unsafe extern "C" fn dealloc_free(pointer: *mut Object) {
    unsafe {
        match (*(*pointer).ty).free {
            Some(free) => free(pointer.cast()),
            None => heap::PyObject_Free(pointer.cast()),
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyOS_double_to_string(
    value: f64,
    code: c_char,
    precision: c_int,
    flags: c_int,
    kind: *mut c_int,
) -> *mut c_char {
    let value = if flags & 0x08 != 0 && value == 0.0 {
        0.0
    } else {
        value
    };
    if !kind.is_null() {
        let tag = if value.is_nan() {
            2
        } else if value.is_infinite() {
            1
        } else {
            0
        };
        unsafe { *kind = tag };
    }
    guard(null_mut(), |vm| {
        let code = code as u8;
        let mut text = if code == b'r' {
            vm.ctx
                .new_float(value)
                .as_object()
                .repr(vm)?
                .to_string_lossy()
                .into_owned()
        } else {
            let plus = if flags & 0x01 != 0 { "+" } else { "" };
            let alt = if flags & 0x04 != 0 { "#" } else { "" };
            let spec = format!("{plus}{alt}.{precision}{}", char::from(code));
            vm.format(vm.ctx.new_float(value).as_object(), vm.ctx.new_str(spec))?
                .to_string_lossy()
                .into_owned()
        };
        if code == b'r' && flags & 0x01 != 0 && !text.starts_with('-') {
            text.insert(0, '+');
        }
        if flags & 0x02 != 0
            && value.is_finite()
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'+'))
        {
            text.push_str(".0");
        }
        let buffer = heap::PyMem_Malloc(text.len() + 1).cast::<u8>();
        if buffer.is_null() {
            return Err(vm.new_memory_error(String::new()));
        }
        unsafe {
            buffer.copy_from_nonoverlapping(text.as_ptr(), text.len());
            *buffer.add(text.len()) = 0;
        }
        Ok(buffer.cast())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PySequence_DelItem(pointer: *mut Object, at: isize) -> c_int {
    status(|vm| arg(vm, pointer)?.del_item(vm.ctx.new_int(at).as_object(), vm))
}

#[unsafe(no_mangle)]
pub extern "C" fn PySet_New(iterable: *mut Object) -> *mut Object {
    object(|vm| {
        let ty = vm.ctx.types.set_type.as_object();
        if iterable.is_null() {
            ty.call((), vm)
        } else {
            ty.call((arg(vm, iterable)?,), vm)
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyFrozenSet_New(iterable: *mut Object) -> *mut Object {
    object(|vm| {
        let items = if iterable.is_null() {
            Vec::new()
        } else {
            vm.extract_elements_with(&*arg(vm, iterable)?, Ok)?
        };
        Ok(PyFrozenSet::from_iter(vm, items)?.into_pyobject(vm))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PySet_Add(set: *mut Object, key: *mut Object) -> c_int {
    status(|vm| {
        let (set, key) = (arg(vm, set)?, arg(vm, key)?);
        match set.downcast_ref::<PyFrozenSet>() {
            Some(frozen) => frozen.add_unshared(&key, vm),
            None => vm.call_method(&set, "add", (key,)).map(drop),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PySet_Contains(set: *mut Object, key: *mut Object) -> c_int {
    truth(|vm| {
        vm.call_method(&*arg(vm, set)?, "__contains__", (arg(vm, key)?,))?
            .is_true(vm)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PySet_Discard(set: *mut Object, key: *mut Object) -> c_int {
    truth(|vm| {
        let (set, key) = (arg(vm, set)?, arg(vm, key)?);
        let found = vm
            .call_method(&set, "__contains__", (key.clone(),))?
            .is_true(vm)?;
        if found {
            vm.call_method(&set, "discard", (key,))?;
        }
        Ok(found)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PySet_Pop(set: *mut Object) -> *mut Object {
    object(|vm| vm.call_method(&*arg(vm, set)?, "pop", ()))
}

#[unsafe(no_mangle)]
pub extern "C" fn PySet_Size(set: *mut Object) -> isize {
    size(|vm| arg(vm, set)?.length(vm))
}

#[unsafe(no_mangle)]
pub extern "C" fn PyWeakref_GetRef(reference: *mut Object, out: *mut *mut Object) -> c_int {
    guard(-1, |vm| {
        let target = arg(vm, reference)?.call((), vm)?;
        let alive = !vm.is_none(&target);
        unsafe {
            *out = if alive {
                new_ref(vm, &target)
            } else {
                null_mut()
            }
        };
        Ok(c_int::from(alive))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyUnicode_Find(
    text: *mut Object,
    needle: *mut Object,
    start: isize,
    end: isize,
    direction: c_int,
) -> isize {
    guard(-2, |vm| {
        let method = if direction > 0 { "find" } else { "rfind" };
        vm.call_method(&*arg(vm, text)?, method, (arg(vm, needle)?, start, end))?
            .try_to_value(vm)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyUnicode_Split(
    text: *mut Object,
    separator: *mut Object,
    limit: isize,
) -> *mut Object {
    object(|vm| {
        let separator = if separator.is_null() {
            vm.ctx.none()
        } else {
            arg(vm, separator)?
        };
        vm.call_method(&*arg(vm, text)?, "split", (separator, limit))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyUnicode_FromWideChar(data: *const u32, length: isize) -> *mut Object {
    object(|vm| {
        let length = if length < 0 {
            let mut at = 0;
            while unsafe { *data.add(at) } != 0 {
                at += 1;
            }
            at
        } else {
            length.unsigned_abs()
        };
        let units = if length == 0 {
            &[][..]
        } else {
            unsafe { slice::from_raw_parts(data, length) }
        };
        let mut text = Wtf8Buf::new();
        for &unit in units {
            text.push(crate::bridge::code_point(unit));
        }
        Ok(vm.ctx.new_str(text).into())
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyUnicode_DecodeLocale(
    data: *const c_char,
    _errors: *const c_char,
) -> *mut Object {
    object(|vm| {
        let bytes = vm
            .ctx
            .new_bytes(unsafe { CStr::from_ptr(data) }.to_bytes().to_vec());
        vm.call_method(bytes.as_object(), "decode", ("utf-8", "surrogateescape"))
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyUnicode_EncodeLocale(text: *mut Object, _errors: *const c_char) -> *mut Object {
    PyUnicode_EncodeFSDefault(text)
}

#[unsafe(no_mangle)]
pub extern "C" fn PyOS_FSPath(path: *mut Object) -> *mut Object {
    object(|vm| {
        vm.import("os", 0)?
            .get_attr("fspath", vm)?
            .call((arg(vm, path)?,), vm)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn PyUnicode_EncodeFSDefault(pointer: *mut Object) -> *mut Object {
    object(|vm| vm.call_method(&*arg(vm, pointer)?, "encode", ("utf-8", "surrogateescape")))
}

#[unsafe(no_mangle)]
pub extern "C" fn PyTraceBack_Print(traceback: *mut Object, file: *mut Object) -> c_int {
    status(|vm| {
        vm.import("traceback", 0)?
            .get_attr("print_tb", vm)?
            .call((arg(vm, traceback)?, vm.ctx.none(), arg(vm, file)?), vm)?;
        Ok(())
    })
}
