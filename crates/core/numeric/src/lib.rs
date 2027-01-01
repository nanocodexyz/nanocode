#![forbid(unsafe_code)]

extern crate alloc;

mod complex;
mod float;
mod gcd;
mod integer;
mod limbs;
mod natural;
mod radix;
mod traits;

pub use complex::{Complex, Complex64};
pub use float::{f64_to_ratio, rational_to_f64};
pub use integer::{BigInt, Sign, ToBigInt};
pub use natural::{BigUint, ToBigUint, U32Digits, U64Digits};
pub use traits::{
    ExtendedGcd, FromPrimitive, Integer, Num, One, Pow, PrimInt, Signed, ToPrimitive, Zero,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseBigIntError {
    empty: bool,
}

impl ParseBigIntError {
    pub(crate) const fn empty() -> Self {
        Self { empty: true }
    }

    pub(crate) const fn invalid() -> Self {
        Self { empty: false }
    }
}

impl core::fmt::Display for ParseBigIntError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let message = if self.empty {
            "cannot parse integer from empty string"
        } else {
            "invalid digit found in string"
        };
        message.fmt(f)
    }
}

impl core::error::Error for ParseBigIntError {}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct TryFromBigIntError<T> {
    original: T,
}

impl<T> TryFromBigIntError<T> {
    pub(crate) const fn new(original: T) -> Self {
        Self { original }
    }

    pub fn into_original(self) -> T {
        self.original
    }
}

impl<T> core::fmt::Display for TryFromBigIntError<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        "out of range conversion regarding big integer attempted".fmt(f)
    }
}

impl<T: core::fmt::Debug> core::error::Error for TryFromBigIntError<T> {}
