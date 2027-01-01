use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::iter::{Product, Sum};
use core::ops::{
    Add, AddAssign, BitAnd, BitAndAssign, BitOr, BitOrAssign, BitXor, BitXorAssign, Div, DivAssign,
    Mul, MulAssign, Rem, RemAssign, Shl, ShlAssign, Shr, ShrAssign, Sub, SubAssign,
};
use core::str::FromStr;

use crate::limbs::{self, DoubleLimb, LIMB_BITS, LIMB_BITS_U64, Limb};
use crate::{ParseBigIntError, Pow, TryFromBigIntError, radix};

#[derive(Clone)]
enum Magnitude {
    Small(Limb),
    Large(Vec<Limb>),
}

#[derive(Clone)]
pub struct BigUint {
    magnitude: Magnitude,
}

impl BigUint {
    pub const ZERO: Self = Self::new_const(0);
    pub const ONE: Self = Self::new_const(1);

    pub const fn new_const(value: u32) -> Self {
        Self::from_limb(value as Limb)
    }

    pub(crate) const fn from_limb(value: Limb) -> Self {
        Self {
            magnitude: Magnitude::Small(value),
        }
    }

    pub(crate) fn from_limbs(mut limbs: Vec<Limb>) -> Self {
        limbs::normalize(&mut limbs);
        match limbs.len() {
            0 => Self::ZERO,
            1 => Self::from_limb(limbs[0]),
            _ => Self {
                magnitude: Magnitude::Large(limbs),
            },
        }
    }

    pub(crate) fn from_double_limb(value: DoubleLimb) -> Self {
        let high = (value >> LIMB_BITS) as Limb;
        if high == 0 {
            Self::from_limb(value as Limb)
        } else {
            Self {
                magnitude: Magnitude::Large(vec![value as Limb, high]),
            }
        }
    }

    pub(crate) fn limbs(&self) -> &[Limb] {
        match &self.magnitude {
            Magnitude::Small(0) => &[],
            Magnitude::Small(value) => core::slice::from_ref(value),
            Magnitude::Large(limbs) => limbs,
        }
    }

    pub(crate) fn into_limbs(self) -> Vec<Limb> {
        match self.magnitude {
            Magnitude::Small(0) => Vec::new(),
            Magnitude::Small(value) => vec![value],
            Magnitude::Large(limbs) => limbs,
        }
    }

    pub(crate) const fn small(&self) -> Option<Limb> {
        match self.magnitude {
            Magnitude::Small(value) => Some(value),
            Magnitude::Large(_) => None,
        }
    }

    pub(crate) fn to_double_limb(&self) -> Option<DoubleLimb> {
        match self.limbs() {
            [] => Some(0),
            [low] => Some(DoubleLimb::from(*low)),
            [low, high] => Some(DoubleLimb::from(*low) | (DoubleLimb::from(*high) << LIMB_BITS)),
            _ => None,
        }
    }

    pub const fn is_zero(&self) -> bool {
        matches!(self.magnitude, Magnitude::Small(0))
    }

    pub const fn is_one(&self) -> bool {
        matches!(self.magnitude, Magnitude::Small(1))
    }

    pub(crate) fn signed_parts(&self) -> (bool, &Self) {
        (false, self)
    }

    pub fn new(digits: Vec<u32>) -> Self {
        Self::from_slice(&digits)
    }

    pub fn from_slice(slice: &[u32]) -> Self {
        let limbs = slice
            .chunks(2)
            .map(|pair| {
                Limb::from(pair[0]) | (pair.get(1).map_or(0, |&v| Limb::from(v)) << u32::BITS)
            })
            .collect();
        Self::from_limbs(limbs)
    }

    pub fn assign_from_slice(&mut self, slice: &[u32]) {
        *self = Self::from_slice(slice);
    }

    pub fn from_bytes_be(bytes: &[u8]) -> Self {
        let limbs = bytes
            .rchunks(size_of::<Limb>())
            .map(|chunk| chunk.iter().fold(0, |limb, &b| (limb << 8) | Limb::from(b)))
            .collect();
        Self::from_limbs(limbs)
    }

    pub fn from_bytes_le(bytes: &[u8]) -> Self {
        let limbs = bytes
            .chunks(size_of::<Limb>())
            .map(|chunk| {
                chunk
                    .iter()
                    .rev()
                    .fold(0, |limb, &b| (limb << 8) | Limb::from(b))
            })
            .collect();
        Self::from_limbs(limbs)
    }

    pub fn to_bytes_le(&self) -> Vec<u8> {
        let mut bytes: Vec<u8> = self
            .limbs()
            .iter()
            .flat_map(|limb| limb.to_le_bytes())
            .collect();
        while bytes.last() == Some(&0) {
            bytes.pop();
        }
        bytes
    }

    pub fn to_bytes_be(&self) -> Vec<u8> {
        let mut bytes = self.to_bytes_le();
        bytes.reverse();
        bytes
    }

    pub fn to_u32_digits(&self) -> Vec<u32> {
        self.iter_u32_digits().collect()
    }

    pub fn to_u64_digits(&self) -> Vec<u64> {
        self.limbs().to_vec()
    }

    pub fn iter_u32_digits(&self) -> U32Digits<'_> {
        U32Digits::new(self.limbs())
    }

    pub fn iter_u64_digits(&self) -> U64Digits<'_> {
        U64Digits {
            limbs: self.limbs().iter(),
        }
    }

    pub fn parse_bytes(bytes: &[u8], radix: u32) -> Option<Self> {
        core::str::from_utf8(bytes)
            .ok()
            .and_then(|text| <Self as crate::Num>::from_str_radix(text, radix).ok())
    }

    pub fn to_str_radix(&self, radix: u32) -> String {
        radix::to_string(self.limbs(), radix)
    }

    pub fn bits(&self) -> u64 {
        limbs::bits(self.limbs())
    }

    pub fn trailing_zeros(&self) -> Option<u64> {
        limbs::trailing_zeros(self.limbs())
    }

    pub fn trailing_ones(&self) -> u64 {
        let mut count = 0;
        for &limb in self.limbs() {
            let ones = u64::from(limb.trailing_ones());
            count += ones;
            if ones < LIMB_BITS_U64 {
                break;
            }
        }
        count
    }

    pub fn count_ones(&self) -> u64 {
        self.limbs()
            .iter()
            .map(|limb| u64::from(limb.count_ones()))
            .sum()
    }

    pub fn bit(&self, bit: u64) -> bool {
        limbs::bit(self.limbs(), bit)
    }

    pub fn set_bit(&mut self, bit: u64, value: bool) {
        let index = usize::try_from(bit / LIMB_BITS_U64).expect("bit index fits in memory");
        let mask: Limb = 1 << (bit % LIMB_BITS_U64);
        let mut limbs = core::mem::take(self).into_limbs();
        if value {
            if limbs.len() <= index {
                limbs.resize(index + 1, 0);
            }
            limbs[index] |= mask;
        } else if index < limbs.len() {
            limbs[index] &= !mask;
        }
        *self = Self::from_limbs(limbs);
    }

    pub fn pow(&self, exponent: u32) -> Self {
        self.pow_u64(u64::from(exponent))
    }

    pub(crate) fn pow_u64(&self, exponent: u64) -> Self {
        if exponent == 0 {
            return Self::ONE;
        }
        if self.is_zero() || self.is_one() {
            return self.clone();
        }
        if let Some(zeros) = self.trailing_zeros()
            && zeros + 1 == self.bits()
        {
            return &Self::ONE << zeros.checked_mul(exponent).expect("power fits in memory");
        }
        let mut result = self.limbs().to_vec();
        let top = u64::BITS - 1 - exponent.leading_zeros();
        for bit in (0..top).rev() {
            result = limbs::square(&result);
            if (exponent >> bit) & 1 == 1 {
                result = limbs::mul(&result, self.limbs());
            }
        }
        Self::from_limbs(result)
    }

    pub fn modpow(&self, exponent: &Self, modulus: &Self) -> Self {
        assert!(
            !modulus.is_zero(),
            "attempt to calculate with zero modulus!"
        );
        if modulus.is_one() {
            return Self::ZERO;
        }
        let base = self % modulus;
        let modulus_limbs = modulus.limbs();
        let mut result: Vec<Limb> = vec![1];
        for bit in (0..exponent.bits()).rev() {
            let squared = limbs::square(&result);
            result = limbs::div_rem(limbs::trim(&squared), modulus_limbs).1;
            if exponent.bit(bit) {
                let product = limbs::mul(&result, base.limbs());
                result = limbs::div_rem(&product, modulus_limbs).1;
            }
        }
        Self::from_limbs(result)
    }

    pub fn sqrt(&self) -> Self {
        self.nth_root(2)
    }

    pub fn cbrt(&self) -> Self {
        self.nth_root(3)
    }

    pub fn nth_root(&self, degree: u32) -> Self {
        assert!(degree != 0, "root degree must be at least 1");
        if self.is_zero() || degree == 1 {
            return self.clone();
        }
        let bits = self.bits();
        if bits <= u64::from(degree) {
            return Self::ONE;
        }
        let mut estimate = &Self::ONE << bits.div_ceil(u64::from(degree));
        let (degree_less_one, degree_value) = (Self::from(degree - 1), Self::from(degree));
        loop {
            let power = estimate.pow_u64(u64::from(degree - 1));
            let next = (&degree_less_one * &estimate + self / &power) / &degree_value;
            if next >= estimate {
                return estimate;
            }
            estimate = next;
        }
    }

    pub fn modinv(&self, modulus: &Self) -> Option<Self> {
        assert!(
            !modulus.is_zero(),
            "attempt to calculate with zero modulus!"
        );
        if modulus.is_one() {
            return Some(Self::ZERO);
        }
        let residue = self % modulus;
        if residue.is_zero() {
            return None;
        }
        let modulus_signed = crate::BigInt::from(modulus.clone());
        let egcd = crate::BigInt::from(residue).extended_gcd(&modulus_signed);
        if !egcd.gcd.magnitude().is_one() {
            return None;
        }
        let mut inverse = egcd.x % &modulus_signed;
        if inverse.is_negative_value() {
            inverse += &modulus_signed;
        }
        inverse.into_biguint()
    }

    pub(crate) fn div_rem_value(&self, other: &Self) -> (Self, Self) {
        assert!(!other.is_zero(), "division by zero");
        if let (Some(left), Some(right)) = (self.small(), other.small()) {
            return (Self::from_limb(left / right), Self::from_limb(left % right));
        }
        let (quotient, remainder) = limbs::div_rem(self.limbs(), other.limbs());
        (Self::from_limbs(quotient), Self::from_limbs(remainder))
    }

    pub(crate) fn shl_bits(&self, bits: u64) -> Self {
        if bits == 0 || self.is_zero() {
            return self.clone();
        }
        if let Some(value) = self.small()
            && bits < LIMB_BITS_U64
            && value.leading_zeros() as u64 >= bits
        {
            return Self::from_limb(value << bits);
        }
        Self::from_limbs(limbs::shl(self.limbs(), bits))
    }

    pub(crate) fn shr_bits(&self, bits: u64) -> Self {
        if let Some(value) = self.small() {
            return Self::from_limb(if bits >= LIMB_BITS_U64 {
                0
            } else {
                value >> bits
            });
        }
        Self::from_limbs(limbs::shr(self.limbs(), bits))
    }

    pub(crate) fn shl_signed(&self, bits: i128) -> Self {
        if bits >= 0 {
            self.shl_bits(u64::try_from(bits).expect("shift fits in memory"))
        } else {
            self.shr_bits(u64::try_from(bits.unsigned_abs()).unwrap_or(u64::MAX))
        }
    }

    pub(crate) fn shr_signed(&self, bits: i128) -> Self {
        self.shl_signed(bits.saturating_neg())
    }
}

pub struct U32Digits<'a> {
    limbs: &'a [Limb],
    front: usize,
    back: usize,
}

impl<'a> U32Digits<'a> {
    fn new(limbs: &'a [Limb]) -> Self {
        let trim_high = usize::from(limbs.last().is_some_and(|&top| top >> u32::BITS == 0));
        Self {
            limbs,
            front: 0,
            back: 2 * limbs.len() - trim_high,
        }
    }

    fn digit_at(&self, index: usize) -> u32 {
        (self.limbs[index / 2] >> ((index & 1) as u32 * u32::BITS)) as u32
    }
}

impl Iterator for U32Digits<'_> {
    type Item = u32;
    fn next(&mut self) -> Option<u32> {
        if self.front == self.back {
            return None;
        }
        let digit = self.digit_at(self.front);
        self.front += 1;
        Some(digit)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = self.back - self.front;
        (len, Some(len))
    }
}

impl DoubleEndedIterator for U32Digits<'_> {
    fn next_back(&mut self) -> Option<u32> {
        if self.front == self.back {
            return None;
        }
        self.back -= 1;
        Some(self.digit_at(self.back))
    }
}

impl ExactSizeIterator for U32Digits<'_> {}
impl core::iter::FusedIterator for U32Digits<'_> {}

pub struct U64Digits<'a> {
    limbs: core::slice::Iter<'a, Limb>,
}

impl Iterator for U64Digits<'_> {
    type Item = u64;
    fn next(&mut self) -> Option<u64> {
        self.limbs.next().copied()
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.limbs.size_hint()
    }
}

impl DoubleEndedIterator for U64Digits<'_> {
    fn next_back(&mut self) -> Option<u64> {
        self.limbs.next_back().copied()
    }
}

impl ExactSizeIterator for U64Digits<'_> {}

impl PartialEq for BigUint {
    fn eq(&self, other: &Self) -> bool {
        self.limbs() == other.limbs()
    }
}

impl Eq for BigUint {}

impl Hash for BigUint {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.limbs().hash(state);
    }
}

impl Ord for BigUint {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.small(), other.small()) {
            (Some(left), Some(right)) => left.cmp(&right),
            _ => limbs::compare(self.limbs(), other.limbs()),
        }
    }
}

fn add_values(left: &BigUint, right: &BigUint) -> BigUint {
    if let (Some(a), Some(b)) = (left.small(), right.small()) {
        return BigUint::from_double_limb(DoubleLimb::from(a) + DoubleLimb::from(b));
    }
    BigUint::from_limbs(limbs::add(left.limbs(), right.limbs()))
}

fn sub_values(left: &BigUint, right: &BigUint) -> BigUint {
    let result = match (left.small(), right.small()) {
        (Some(a), Some(b)) => a.checked_sub(b).map(BigUint::from_limb),
        _ => match limbs::compare(left.limbs(), right.limbs()) {
            Ordering::Less => None,
            Ordering::Equal => Some(BigUint::ZERO),
            Ordering::Greater => Some(BigUint::from_limbs(limbs::sub(left.limbs(), right.limbs()))),
        },
    };
    result.expect("Cannot subtract a Natural from a smaller Natural")
}

fn mul_values(left: &BigUint, right: &BigUint) -> BigUint {
    if let (Some(a), Some(b)) = (left.small(), right.small()) {
        return BigUint::from_double_limb(DoubleLimb::from(a) * DoubleLimb::from(b));
    }
    BigUint::from_limbs(limbs::mul(left.limbs(), right.limbs()))
}

fn div_values(left: &BigUint, right: &BigUint) -> BigUint {
    left.div_rem_value(right).0
}

fn rem_values(left: &BigUint, right: &BigUint) -> BigUint {
    assert!(!right.is_zero(), "division by zero");
    if let (Some(a), Some(b)) = (left.small(), right.small()) {
        return BigUint::from_limb(a % b);
    }
    if let Some(divisor) = right.small() {
        return BigUint::from_limb(limbs::rem_limb(left.limbs(), divisor));
    }
    left.div_rem_value(right).1
}

pub(crate) fn bitwise_values(
    left: &BigUint,
    right: &BigUint,
    op: fn(Limb, Limb) -> Limb,
) -> BigUint {
    let (left, right) = (left.limbs(), right.limbs());
    let limbs = (0..left.len().max(right.len()))
        .map(|i| {
            op(
                left.get(i).copied().unwrap_or(0),
                right.get(i).copied().unwrap_or(0),
            )
        })
        .collect();
    BigUint::from_limbs(limbs)
}

pub(crate) fn fmt_radix(
    negative: bool,
    mag: &BigUint,
    radix: u32,
    prefix: &str,
    upper: bool,
    f: &mut fmt::Formatter<'_>,
) -> fmt::Result {
    let mut digits = mag.to_str_radix(radix);
    if upper {
        digits.make_ascii_uppercase();
    }
    f.pad_integral(!negative, prefix, &digits)
}

macro_rules! impl_binop {
    ($lhs:ty, $rhs:ty, $out:ty, $trait:ident, $method:ident, |$a:ident, $b:ident| $body:expr) => {
        impl $trait<$rhs> for $lhs {
            type Output = $out;
            fn $method(self, other: $rhs) -> $out {
                let ($a, $b) = (&self, &other);
                $body
            }
        }
        impl $trait<&$rhs> for $lhs {
            type Output = $out;
            fn $method(self, other: &$rhs) -> $out {
                let ($a, $b) = (&self, other);
                $body
            }
        }
        impl $trait<$rhs> for &$lhs {
            type Output = $out;
            fn $method(self, other: $rhs) -> $out {
                let ($a, $b) = (self, &other);
                $body
            }
        }
        impl $trait<&$rhs> for &$lhs {
            type Output = $out;
            fn $method(self, other: &$rhs) -> $out {
                let ($a, $b) = (self, other);
                $body
            }
        }
    };
}

macro_rules! impl_assign {
    ($lhs:ty, $rhs:ty, $trait:ident, $method:ident, |$a:ident, $b:ident| $body:expr) => {
        impl $trait<$rhs> for $lhs {
            fn $method(&mut self, other: $rhs) {
                let ($a, $b) = (&*self, &other);
                *self = $body;
            }
        }
        impl $trait<&$rhs> for $lhs {
            fn $method(&mut self, other: &$rhs) {
                let ($a, $b) = (&*self, other);
                *self = $body;
            }
        }
    };
}

macro_rules! forward_binary_ops {
    ($type:ty; $(($trait:ident, $method:ident, $assign:ident, $assign_method:ident, |$a:ident, $b:ident| $body:expr)),*) => {$(
        impl_binop!($type, $type, $type, $trait, $method, |$a, $b| $body);
        impl_assign!($type, $type, $assign, $assign_method, |$a, $b| $body);
    )*};
}

macro_rules! forward_primitive_ops {
    ($type:ty, $prim:ty; $(($trait:ident, $method:ident, $assign:ident, $assign_method:ident, $func:path)),*) => {$(
        impl_binop!($type, $prim, $type, $trait, $method, |a, b| $func(a, &<$type>::from(*b)));
        impl_binop!($prim, $type, $type, $trait, $method, |a, b| $func(&<$type>::from(*a), b));
        impl_assign!($type, $prim, $assign, $assign_method, |a, b| $func(a, &<$type>::from(*b)));
    )*};
}

macro_rules! forward_shift {
    ($type:ty; $($prim:ty),*) => {$(
        impl_binop!($type, $prim, $type, Shl, shl, |a, b| a.shl_signed(*b as i128));
        impl_binop!($type, $prim, $type, Shr, shr, |a, b| a.shr_signed(*b as i128));
        impl_assign!($type, $prim, ShlAssign, shl_assign, |a, b| a.shl_signed(*b as i128));
        impl_assign!($type, $prim, ShrAssign, shr_assign, |a, b| a.shr_signed(*b as i128));
    )*};
}

macro_rules! forward_pow {
    ($type:ty; $($prim:ty),*) => {
        $(impl_binop!($type, $prim, $type, Pow, pow, |a, e| a.pow_u64(*e as u64));)*
        impl_binop!($type, BigUint, $type, Pow, pow, |a, e| a
            .pow_u64(crate::natural::pow_exponent_of(e)));
    };
}

macro_rules! impl_radix_format {
    ($type:ty; $(($trait:ident, $radix:expr, $prefix:expr, $upper:expr)),*) => {$(
        impl fmt::$trait for $type {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let (negative, mag) = self.signed_parts();
                if !negative
                    && let Some(value) = mag.small()
                {
                    return fmt::$trait::fmt(&value, f);
                }
                crate::natural::fmt_radix(negative, mag, $radix, $prefix, $upper, f)
            }
        }
    )*};
}

macro_rules! impl_common_big_traits {
    ($type:ty) => {
        impl Default for $type {
            fn default() -> Self {
                Self::ZERO
            }
        }
        impl PartialOrd for $type {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        impl fmt::Debug for $type {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(self, f)
            }
        }
        impl FromStr for $type {
            type Err = ParseBigIntError;
            fn from_str(text: &str) -> Result<Self, ParseBigIntError> {
                <Self as crate::Num>::from_str_radix(text, 10)
            }
        }
        impl crate::Zero for $type {
            fn zero() -> Self {
                Self::ZERO
            }
            fn is_zero(&self) -> bool {
                self.signed_parts().1.is_zero()
            }
        }
        impl crate::One for $type {
            fn one() -> Self {
                Self::ONE
            }
            fn is_one(&self) -> bool {
                let (neg, mag) = self.signed_parts();
                !neg && mag.is_one()
            }
        }
        impl<T> Sum<T> for $type
        where
            Self: Add<T, Output = Self>,
        {
            fn sum<I: Iterator<Item = T>>(iter: I) -> Self {
                iter.fold(Self::ZERO, Add::add)
            }
        }
        impl<T> Product<T> for $type
        where
            Self: Mul<T, Output = Self>,
        {
            fn product<I: Iterator<Item = T>>(iter: I) -> Self {
                iter.fold(Self::ONE, Mul::mul)
            }
        }
        impl crate::ToPrimitive for $type {
            fn to_i128(&self) -> Option<i128> {
                i128::try_from(self).ok()
            }
            fn to_u128(&self) -> Option<u128> {
                u128::try_from(self).ok()
            }
            fn to_f32(&self) -> Option<f32> {
                let (negative, mag) = self.signed_parts();
                crate::float::natural_to_f32(mag.limbs(), negative)
            }
            fn to_f64(&self) -> Option<f64> {
                let (negative, mag) = self.signed_parts();
                crate::float::natural_to_f64(mag.limbs(), negative)
            }
        }
        impl_radix_format!($type;
            (Display, 10, "", false),
            (Binary, 2, "0b", false),
            (Octal, 8, "0o", false),
            (LowerHex, 16, "0x", false),
            (UpperHex, 16, "0x", true)
        );
    };
}

pub(crate) use {
    forward_binary_ops, forward_pow, forward_primitive_ops, forward_shift, impl_assign, impl_binop,
    impl_common_big_traits, impl_radix_format,
};

impl_common_big_traits!(BigUint);

forward_binary_ops!(BigUint;
    (Add, add, AddAssign, add_assign, |a, b| add_values(a, b)),
    (Sub, sub, SubAssign, sub_assign, |a, b| sub_values(a, b)),
    (Mul, mul, MulAssign, mul_assign, |a, b| mul_values(a, b)),
    (Div, div, DivAssign, div_assign, |a, b| div_values(a, b)),
    (Rem, rem, RemAssign, rem_assign, |a, b| rem_values(a, b)),
    (BitAnd, bitand, BitAndAssign, bitand_assign, |a, b| bitwise_values(a, b, |x, y| x & y)),
    (BitOr, bitor, BitOrAssign, bitor_assign, |a, b| bitwise_values(a, b, |x, y| x | y)),
    (BitXor, bitxor, BitXorAssign, bitxor_assign, |a, b| bitwise_values(a, b, |x, y| x ^ y))
);

macro_rules! unsigned_primitive {
    ($($prim:ty),*) => {$(
        impl From<$prim> for BigUint {
            fn from(value: $prim) -> Self {
                Self::from_double_limb(value as DoubleLimb)
            }
        }
        impl ToBigUint for $prim {
            fn to_biguint(&self) -> Option<BigUint> {
                Some(BigUint::from(*self))
            }
        }
        forward_primitive_ops!(BigUint, $prim;
            (Add, add, AddAssign, add_assign, add_values),
            (Sub, sub, SubAssign, sub_assign, sub_values),
            (Mul, mul, MulAssign, mul_assign, mul_values),
            (Div, div, DivAssign, div_assign, div_values),
            (Rem, rem, RemAssign, rem_assign, rem_values)
        );
    )*};
}

unsigned_primitive!(u8, u16, u32, u64, usize, u128);
forward_pow!(BigUint; u8, u16, u32, u64, usize, u128);
forward_shift!(BigUint; u8, u16, u32, u64, usize, u128, i8, i16, i32, i64, isize, i128);

macro_rules! try_from_biguint {
    ($($prim:ty),*) => {$(
        impl TryFrom<&BigUint> for $prim {
            type Error = TryFromBigIntError<()>;
            fn try_from(value: &BigUint) -> Result<Self, Self::Error> {
                value
                    .to_double_limb()
                    .and_then(|wide| <$prim>::try_from(wide).ok())
                    .ok_or(TryFromBigIntError::new(()))
            }
        }
        impl TryFrom<BigUint> for $prim {
            type Error = TryFromBigIntError<BigUint>;
            fn try_from(value: BigUint) -> Result<Self, Self::Error> {
                <$prim>::try_from(&value).map_err(|_| TryFromBigIntError::new(value))
            }
        }
    )*};
}

try_from_biguint!(
    u8, u16, u32, u64, usize, u128, i8, i16, i32, i64, isize, i128
);

macro_rules! try_into_biguint {
    ($($prim:ty),*) => {$(
        impl TryFrom<$prim> for BigUint {
            type Error = TryFromBigIntError<()>;
            fn try_from(value: $prim) -> Result<Self, Self::Error> {
                u128::try_from(value)
                    .map(Self::from)
                    .map_err(|_| TryFromBigIntError::new(()))
            }
        }
        impl ToBigUint for $prim {
            fn to_biguint(&self) -> Option<BigUint> {
                BigUint::try_from(*self).ok()
            }
        }
    )*};
}

try_into_biguint!(i8, i16, i32, i64, isize, i128);

impl From<bool> for BigUint {
    fn from(value: bool) -> Self {
        Self::from_limb(Limb::from(value))
    }
}

pub(crate) fn pow_exponent_of(exponent: &BigUint) -> u64 {
    match exponent.limbs() {
        [] => 0,
        [value] => *value,
        _ => u64::MAX,
    }
}

impl crate::Num for BigUint {
    type FromStrRadixErr = ParseBigIntError;
    fn from_str_radix(text: &str, radix: u32) -> Result<Self, ParseBigIntError> {
        radix::parse_natural(text, radix).map(Self::from_limbs)
    }
}

impl crate::FromPrimitive for BigUint {
    fn from_i128(value: i128) -> Option<Self> {
        Self::try_from(value).ok()
    }
    fn from_u128(value: u128) -> Option<Self> {
        Some(Self::from(value))
    }
    fn from_f64(value: f64) -> Option<Self> {
        crate::float::f64_to_natural(value)
            .map(|(negative, magnitude)| if negative { Self::ZERO } else { magnitude })
    }
}

impl crate::Integer for BigUint {
    fn div_mod_floor(&self, other: &Self) -> (Self, Self) {
        self.div_rem_value(other)
    }
    fn div_ceil(&self, other: &Self) -> Self {
        let (quotient, remainder) = self.div_rem_value(other);
        if remainder.is_zero() {
            quotient
        } else {
            quotient + 1u32
        }
    }
    fn gcd(&self, other: &Self) -> Self {
        crate::gcd::gcd(self, other)
    }
    fn lcm(&self, other: &Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self::ZERO;
        }
        self / &crate::gcd::gcd(self, other) * other
    }
    fn is_multiple_of(&self, other: &Self) -> bool {
        if other.is_zero() {
            self.is_zero()
        } else {
            (self % other).is_zero()
        }
    }
    fn is_even(&self) -> bool {
        self.limbs().first().is_none_or(|limb| limb & 1 == 0)
    }
    fn div_rem(&self, other: &Self) -> (Self, Self) {
        self.div_rem_value(other)
    }
}

pub trait ToBigUint {
    fn to_biguint(&self) -> Option<BigUint>;
}

impl ToBigUint for BigUint {
    fn to_biguint(&self) -> Option<BigUint> {
        Some(self.clone())
    }
}

impl ToBigUint for f32 {
    fn to_biguint(&self) -> Option<BigUint> {
        <BigUint as crate::FromPrimitive>::from_f32(*self)
    }
}

impl ToBigUint for f64 {
    fn to_biguint(&self) -> Option<BigUint> {
        <BigUint as crate::FromPrimitive>::from_f64(*self)
    }
}
