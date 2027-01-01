use std::{ffi::c_int, mem::transmute_copy};

use crate::module::arity_tables;

thread_local! {
    static PARAMS: crate::address::AddressMap<usize> = collect();
}

fn collect() -> crate::address::AddressMap<usize> {
    let mut params = crate::address::map();
    for table in arity_tables() {
        let mut at = table;
        loop {
            let (function, count) = unsafe { (*at, *at.add(1)) };
            if function == 0 {
                break;
            }
            params.insert(function, count);
            at = unsafe { at.add(2) };
        }
    }
    params
}

fn declared(function: usize, expected: usize) -> Option<usize> {
    PARAMS
        .with(|params| params.get(&function).copied())
        .filter(|&count| count != expected && count <= WIDEST)
}

pub trait Word: Copy {
    fn word(self) -> usize;
}

impl<T> Word for *mut T {
    fn word(self) -> usize {
        self as usize
    }
}

impl<T> Word for *const T {
    fn word(self) -> usize {
        self as usize
    }
}

impl Word for isize {
    fn word(self) -> usize {
        self.cast_unsigned()
    }
}

impl Word for c_int {
    fn word(self) -> usize {
        self as isize as usize
    }
}

const WIDEST: usize = 4;

unsafe fn widened<R>(function: usize, count: usize, [a, b, c, d]: [usize; WIDEST]) -> R {
    unsafe {
        match count {
            0 => transmute_copy::<usize, unsafe extern "C" fn() -> R>(&function)(),
            1 => transmute_copy::<usize, unsafe extern "C" fn(usize) -> R>(&function)(a),
            2 => transmute_copy::<usize, unsafe extern "C" fn(usize, usize) -> R>(&function)(a, b),
            3 => {
                transmute_copy::<usize, unsafe extern "C" fn(usize, usize, usize) -> R>(&function)(
                    a, b, c,
                )
            }
            _ => transmute_copy::<usize, unsafe extern "C" fn(usize, usize, usize, usize) -> R>(
                &function,
            )(a, b, c, d),
        }
    }
}

macro_rules! define_call {
    ($name:ident, $arity:literal, [$($arg:ident: $ty:ident),+], [$($pad:expr),*]) => {
        pub unsafe fn $name<$($ty: Word,)+ R>(
            function: unsafe extern "C" fn($($ty),+) -> R,
            $($arg: $ty),+
        ) -> R {
            match declared(function as usize, $arity) {
                Some(count) => unsafe { widened(function as usize, count, [$($arg.word(),)+ $($pad),*]) },
                None => unsafe { function($($arg),+) },
            }
        }
    };
}

define_call!(call1, 1, [a: A], [0, 0, 0]);
define_call!(call2, 2, [a: A, b: B], [0, 0]);
define_call!(call3, 3, [a: A, b: B, c: C], [0]);
define_call!(call4, 4, [a: A, b: B, c: C, d: D], []);
