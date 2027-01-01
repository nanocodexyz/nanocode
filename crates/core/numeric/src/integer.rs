use alloc::string::String;
use alloc::vec::Vec;
use core::cmp::Ordering;
use core::fmt;
use core::iter::{Product, Sum};
use core::ops::{
    Add, AddAssign, BitAnd, BitAndAssign, BitOr, BitOrAssign, BitXor, BitXorAssign, Div, DivAssign,
    Mul, MulAssign, Neg, Not, Rem, RemAssign, Shl, ShlAssign, Shr, ShrAssign, Sub, SubAssign,
};
use core::str::FromStr;

use crate::limbs::{self, Limb};
use crate::natural::{
    forward_binary_ops, forward_pow, forward_primitive_ops, forward_shift, impl_assign, impl_binop,
    impl_common_big_traits, impl_radix_format,
};
use crate::{BigUint, ParseBigIntError, Pow, TryFromBigIntError, U32Digits, U64Digits};

#[derive(PartialEq, PartialOrd, Eq, Ord, Copy, Clone, Debug, Hash)]
pub enum Sign {
    Minus,
    NoSign,
    Plus,
}

impl Neg for Sign {
    type Output = Self;
    fn neg(self) -> Self {
        match self {
            Self::Minus => Self::Plus,
            Self::NoSign => Self::NoSign,
            Self::Plus => Self::Minus,
        }
    }
}

impl Mul for Sign {
    type Output = Self;
    fn mul(self, other: Self) -> Self {
        match (self, other) {
            (Self::NoSign, _) | (_, Self::NoSign) => Self::NoSign,
            (Self::Plus, Self::Plus) | (Self::Minus, Self::Minus) => Self::Plus,
            (Self::Plus, Self::Minus) | (Self::Minus, Self::Plus) => Self::Minus,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct BigInt {
    sign: Sign,
    magnitude: BigUint,
}

impl BigInt {
    pub const ZERO: Self = Self::new_const(0);
    pub const ONE: Self = Self::new_const(1);

    pub const fn new_const(value: i32) -> Self {
        let sign = if value < 0 {
            Sign::Minus
        } else if value == 0 {
            Sign::NoSign
        } else {
            Sign::Plus
        };
        Self {
            sign,
            magnitude: BigUint::from_limb(value.unsigned_abs() as Limb),
        }
    }

    pub(crate) const fn from_parts(negative: bool, magnitude: BigUint) -> Self {
        let sign = if magnitude.is_zero() {
            Sign::NoSign
        } else if negative {
            Sign::Minus
        } else {
            Sign::Plus
        };
        Self { sign, magnitude }
    }

    #[inline]
    pub const fn inline_i64(&self) -> Option<i64> {
        let Some(magnitude) = self.magnitude.small() else {
            return None;
        };
        if matches!(self.sign, Sign::Minus) {
            if magnitude <= 1 << 63 {
                Some((magnitude as i64).wrapping_neg())
            } else {
                None
            }
        } else if magnitude <= i64::MAX as Limb {
            Some(magnitude as i64)
        } else {
            None
        }
    }

    pub(crate) fn is_negative_value(&self) -> bool {
        self.sign == Sign::Minus
    }

    pub(crate) fn is_zero_value(&self) -> bool {
        self.sign == Sign::NoSign
    }

    pub(crate) fn signed_parts(&self) -> (bool, &BigUint) {
        (self.is_negative_value(), &self.magnitude)
    }

    pub fn new(sign: Sign, digits: Vec<u32>) -> Self {
        Self::from_biguint(sign, BigUint::new(digits))
    }

    pub fn from_biguint(sign: Sign, magnitude: BigUint) -> Self {
        if sign == Sign::NoSign {
            Self::ZERO
        } else {
            Self::from_parts(sign == Sign::Minus, magnitude)
        }
    }

    pub fn from_slice(sign: Sign, slice: &[u32]) -> Self {
        Self::from_biguint(sign, BigUint::from_slice(slice))
    }

    pub fn assign_from_slice(&mut self, sign: Sign, slice: &[u32]) {
        *self = Self::from_slice(sign, slice);
    }

    pub fn from_bytes_be(sign: Sign, bytes: &[u8]) -> Self {
        Self::from_biguint(sign, BigUint::from_bytes_be(bytes))
    }

    pub fn from_bytes_le(sign: Sign, bytes: &[u8]) -> Self {
        Self::from_biguint(sign, BigUint::from_bytes_le(bytes))
    }

    pub fn from_signed_bytes_be(bytes: &[u8]) -> Self {
        let mut le = bytes.to_vec();
        le.reverse();
        Self::from_signed_bytes_le(&le)
    }

    pub fn from_signed_bytes_le(bytes: &[u8]) -> Self {
        let Some(&last) = bytes.last() else {
            return Self::ZERO;
        };
        if last & 0x80 == 0 {
            return Self::from_biguint(Sign::Plus, BigUint::from_bytes_le(bytes));
        }
        let mut copy = bytes.to_vec();
        twos_complement_bytes(&mut copy);
        Self::from_biguint(Sign::Minus, BigUint::from_bytes_le(&copy))
    }

    pub fn parse_bytes(bytes: &[u8], radix: u32) -> Option<Self> {
        core::str::from_utf8(bytes)
            .ok()
            .and_then(|text| <Self as crate::Num>::from_str_radix(text, radix).ok())
    }

    pub fn to_bytes_be(&self) -> (Sign, Vec<u8>) {
        (self.sign, self.magnitude.to_bytes_be())
    }

    pub fn to_bytes_le(&self) -> (Sign, Vec<u8>) {
        (self.sign, self.magnitude.to_bytes_le())
    }

    pub fn to_u32_digits(&self) -> (Sign, Vec<u32>) {
        (self.sign, self.magnitude.to_u32_digits())
    }

    pub fn to_u64_digits(&self) -> (Sign, Vec<u64>) {
        (self.sign, self.magnitude.to_u64_digits())
    }

    pub fn iter_u32_digits(&self) -> U32Digits<'_> {
        self.magnitude.iter_u32_digits()
    }

    pub fn iter_u64_digits(&self) -> U64Digits<'_> {
        self.magnitude.iter_u64_digits()
    }

    pub fn to_signed_bytes_le(&self) -> Vec<u8> {
        let mut bytes = self.magnitude.to_bytes_le();
        let last = bytes.last().copied().unwrap_or(0);
        let negative = self.is_negative_value();
        if last > 0x7f
            && !(last == 0x80 && bytes.iter().rev().skip(1).all(|&byte| byte == 0) && negative)
        {
            bytes.push(0);
        }
        if negative {
            twos_complement_bytes(&mut bytes);
        }
        bytes
    }

    pub fn to_signed_bytes_be(&self) -> Vec<u8> {
        let mut bytes = self.to_signed_bytes_le();
        bytes.reverse();
        bytes
    }

    pub fn to_str_radix(&self, radix: u32) -> String {
        let digits = self.magnitude.to_str_radix(radix);
        if self.is_negative_value() {
            alloc::format!("-{digits}")
        } else {
            digits
        }
    }

    pub const fn sign(&self) -> Sign {
        self.sign
    }

    pub const fn magnitude(&self) -> &BigUint {
        &self.magnitude
    }

    pub fn into_parts(self) -> (Sign, BigUint) {
        (self.sign, self.magnitude)
    }

    pub fn bits(&self) -> u64 {
        self.magnitude.bits()
    }

    pub fn to_biguint(&self) -> Option<BigUint> {
        (!self.is_negative_value()).then(|| self.magnitude.clone())
    }

    pub fn into_biguint(self) -> Option<BigUint> {
        (!self.is_negative_value()).then_some(self.magnitude)
    }

    pub fn checked_add(&self, other: &Self) -> Option<Self> {
        Some(self + other)
    }

    pub fn checked_sub(&self, other: &Self) -> Option<Self> {
        Some(self - other)
    }

    pub fn checked_mul(&self, other: &Self) -> Option<Self> {
        Some(self * other)
    }

    pub fn checked_div(&self, other: &Self) -> Option<Self> {
        (!other.is_zero_value()).then(|| self / other)
    }

    pub fn pow(&self, exponent: u32) -> Self {
        self.pow_u64(u64::from(exponent))
    }

    pub(crate) fn pow_u64(&self, exponent: u64) -> Self {
        Self::from_parts(
            self.is_negative_value() && exponent & 1 == 1,
            self.magnitude.pow_u64(exponent),
        )
    }

    pub fn modpow(&self, exponent: &Self, modulus: &Self) -> Self {
        assert!(
            !exponent.is_negative_value(),
            "negative exponentiation is not supported!"
        );
        assert!(
            !modulus.is_zero_value(),
            "attempt to calculate with zero modulus!"
        );
        let mut magnitude = self
            .magnitude
            .modpow(&exponent.magnitude, &modulus.magnitude);
        if magnitude.is_zero() {
            return Self::ZERO;
        }
        if (self.is_negative_value() && exponent.magnitude.bit(0)) != modulus.is_negative_value() {
            magnitude = &modulus.magnitude - &magnitude;
        }
        Self::from_biguint(modulus.sign, magnitude)
    }

    pub fn modinv(&self, modulus: &Self) -> Option<Self> {
        let result = self.magnitude.modinv(&modulus.magnitude)?;
        let (sign, magnitude) = match (self.is_negative_value(), modulus.is_negative_value()) {
            (false, false) => (Sign::Plus, result),
            (true, false) => (Sign::Plus, &modulus.magnitude - &result),
            (false, true) => (Sign::Minus, &modulus.magnitude - &result),
            (true, true) => (Sign::Minus, result),
        };
        Some(Self::from_biguint(sign, magnitude))
    }

    pub fn sqrt(&self) -> Self {
        self.nth_root(2)
    }

    pub fn cbrt(&self) -> Self {
        self.nth_root(3)
    }

    pub fn nth_root(&self, degree: u32) -> Self {
        assert!(
            !(self.is_negative_value() && degree.is_multiple_of(2)),
            "root of degree {degree} is imaginary"
        );
        Self::from_biguint(self.sign, self.magnitude.nth_root(degree))
    }

    pub fn extended_gcd(&self, other: &Self) -> crate::ExtendedGcd<Self> {
        let mut x_pair = (Self::ZERO, Self::ONE);
        let mut y_pair = (Self::ONE, Self::ZERO);
        let mut remainders = (other.clone(), self.clone());
        while !remainders.0.is_zero_value() {
            let quotient = &remainders.1 / &remainders.0;
            let step = |(second, first): (Self, Self)| (first - &quotient * &second, second);
            remainders = step(remainders);
            x_pair = step(x_pair);
            y_pair = step(y_pair);
        }
        if remainders.1 >= Self::ZERO {
            crate::ExtendedGcd {
                gcd: remainders.1,
                x: x_pair.1,
                y: y_pair.1,
            }
        } else {
            crate::ExtendedGcd {
                gcd: -remainders.1,
                x: -x_pair.1,
                y: -y_pair.1,
            }
        }
    }

    pub fn trailing_zeros(&self) -> Option<u64> {
        self.magnitude.trailing_zeros()
    }

    pub fn bit(&self, bit: u64) -> bool {
        if !self.is_negative_value() {
            return self.magnitude.bit(bit);
        }
        let zeros = self
            .magnitude
            .trailing_zeros()
            .expect("a negative value is nonzero");
        match bit.cmp(&zeros) {
            Ordering::Less => false,
            Ordering::Equal => true,
            Ordering::Greater => !self.magnitude.bit(bit),
        }
    }

    pub fn set_bit(&mut self, bit: u64, value: bool) {
        if self.bit(bit) == value {
            return;
        }
        let mask = Self::from(BigUint::ONE.shl_bits(bit));
        if value {
            *self |= &mask;
        } else {
            *self &= &!mask;
        }
    }

    pub(crate) fn shl_signed(&self, bits: i128) -> Self {
        if bits >= 0 {
            Self::from_parts(self.is_negative_value(), self.magnitude.shl_signed(bits))
        } else {
            let shift = u64::try_from(bits.unsigned_abs()).unwrap_or(u64::MAX);
            let shifted = self.magnitude.shr_bits(shift);
            if self.is_negative_value()
                && self.magnitude.trailing_zeros().is_some_and(|z| z < shift)
            {
                Self::from_parts(true, shifted + 1u32)
            } else {
                Self::from_parts(self.is_negative_value(), shifted)
            }
        }
    }

    pub(crate) fn shr_signed(&self, bits: i128) -> Self {
        self.shl_signed(bits.saturating_neg())
    }

    pub(crate) fn div_rem_truncate(&self, other: &Self) -> (Self, Self) {
        assert!(!other.is_zero_value(), "division by zero");
        let (quotient, remainder) = self.magnitude.div_rem_value(&other.magnitude);
        (
            Self::from_parts(
                self.is_negative_value() != other.is_negative_value(),
                quotient,
            ),
            Self::from_parts(self.is_negative_value(), remainder),
        )
    }

    pub(crate) fn div_mod_floor_values(&self, other: &Self) -> (Self, Self) {
        let (quotient, remainder) = self.div_rem_truncate(other);
        if !remainder.is_zero_value() && remainder.is_negative_value() != other.is_negative_value()
        {
            (quotient - 1u32, remainder + other)
        } else {
            (quotient, remainder)
        }
    }

    fn bitwise(&self, other: &Self, op: fn(Limb, Limb) -> Limb) -> Self {
        if !self.is_negative_value() && !other.is_negative_value() {
            return Self::from_parts(
                false,
                crate::natural::bitwise_values(&self.magnitude, &other.magnitude, op),
            );
        }
        let length = self
            .magnitude
            .limbs()
            .len()
            .max(other.magnitude.limbs().len())
            + 1;
        let to_twos = |v: &Self| {
            let mut result = v.magnitude.limbs().to_vec();
            result.resize(length, 0);
            if v.is_negative_value() {
                limbs::twos_complement_in_place(&mut result);
            }
            result
        };
        let (left, right) = (to_twos(self), to_twos(other));
        let mut combined: Vec<Limb> = left.iter().zip(&right).map(|(&a, &b)| op(a, b)).collect();
        let negative = combined[length - 1] >> (Limb::BITS - 1) == 1;
        if negative {
            limbs::twos_complement_in_place(&mut combined);
        }
        Self::from_parts(negative, BigUint::from_limbs(combined))
    }
}

fn twos_complement_bytes(bytes: &mut [u8]) {
    let mut carry = true;
    for byte in bytes {
        let (value, overflow) = (!*byte).overflowing_add(u8::from(carry));
        *byte = value;
        carry = overflow;
    }
}

impl Ord for BigInt {
    fn cmp(&self, other: &Self) -> Ordering {
        self.sign.cmp(&other.sign).then_with(|| match self.sign {
            Sign::Minus => other.magnitude.cmp(&self.magnitude),
            Sign::NoSign => Ordering::Equal,
            Sign::Plus => self.magnitude.cmp(&other.magnitude),
        })
    }
}

fn add_with_sign(left: &BigInt, right: &BigInt, right_negative: bool) -> BigInt {
    if right.is_zero_value() {
        return left.clone();
    }
    if left.is_zero_value() {
        return BigInt::from_parts(right_negative, right.magnitude.clone());
    }
    let left_negative = left.is_negative_value();
    if left_negative == right_negative {
        return BigInt::from_parts(left_negative, &left.magnitude + &right.magnitude);
    }
    match left.magnitude.cmp(&right.magnitude) {
        Ordering::Equal => BigInt::ZERO,
        Ordering::Greater => BigInt::from_parts(left_negative, &left.magnitude - &right.magnitude),
        Ordering::Less => BigInt::from_parts(right_negative, &right.magnitude - &left.magnitude),
    }
}

fn add_values(left: &BigInt, right: &BigInt) -> BigInt {
    add_with_sign(left, right, right.is_negative_value())
}

fn sub_values(left: &BigInt, right: &BigInt) -> BigInt {
    add_with_sign(
        left,
        right,
        !right.is_negative_value() && !right.is_zero_value(),
    )
}

fn mul_values(left: &BigInt, right: &BigInt) -> BigInt {
    BigInt::from_parts(
        left.is_negative_value() != right.is_negative_value(),
        &left.magnitude * &right.magnitude,
    )
}

fn div_values(left: &BigInt, right: &BigInt) -> BigInt {
    left.div_rem_truncate(right).0
}

fn rem_values(left: &BigInt, right: &BigInt) -> BigInt {
    assert!(!right.is_zero_value(), "division by zero");
    BigInt::from_parts(left.is_negative_value(), &left.magnitude % &right.magnitude)
}

impl_common_big_traits!(BigInt);

forward_binary_ops!(BigInt;
    (Add, add, AddAssign, add_assign, |a, b| add_values(a, b)),
    (Sub, sub, SubAssign, sub_assign, |a, b| sub_values(a, b)),
    (Mul, mul, MulAssign, mul_assign, |a, b| mul_values(a, b)),
    (Div, div, DivAssign, div_assign, |a, b| div_values(a, b)),
    (Rem, rem, RemAssign, rem_assign, |a, b| rem_values(a, b)),
    (BitAnd, bitand, BitAndAssign, bitand_assign, |a, b| a.bitwise(b, |x, y| x & y)),
    (BitOr, bitor, BitOrAssign, bitor_assign, |a, b| a.bitwise(b, |x, y| x | y)),
    (BitXor, bitxor, BitXorAssign, bitxor_assign, |a, b| a.bitwise(b, |x, y| x ^ y))
);

impl Neg for BigInt {
    type Output = Self;
    fn neg(mut self) -> Self {
        self.sign = -self.sign;
        self
    }
}

impl Neg for &BigInt {
    type Output = BigInt;
    fn neg(self) -> BigInt {
        BigInt {
            sign: -self.sign,
            magnitude: self.magnitude.clone(),
        }
    }
}

impl Not for BigInt {
    type Output = Self;
    fn not(self) -> Self {
        !&self
    }
}

impl Not for &BigInt {
    type Output = BigInt;
    fn not(self) -> BigInt {
        if self.is_negative_value() {
            BigInt::from_parts(false, &self.magnitude - &BigUint::ONE)
        } else {
            BigInt::from_parts(true, &self.magnitude + &BigUint::ONE)
        }
    }
}

macro_rules! from_small_primitive {
    ($($prim:ty),*) => {$(
        impl From<$prim> for BigInt {
            #[inline]
            fn from(value: $prim) -> Self {
                let value = value as i128;
                Self::from_parts(value < 0, BigUint::from_limb(value.unsigned_abs() as Limb))
            }
        }
    )*};
}

from_small_primitive!(i8, i16, i32, i64, isize, u8, u16, u32, u64, usize);

impl From<i128> for BigInt {
    fn from(value: i128) -> Self {
        Self::from_parts(value < 0, BigUint::from_double_limb(value.unsigned_abs()))
    }
}

impl From<u128> for BigInt {
    fn from(value: u128) -> Self {
        Self::from_parts(false, BigUint::from_double_limb(value))
    }
}

macro_rules! integer_primitive {
    ($($prim:ty),*) => {$(
        forward_primitive_ops!(BigInt, $prim;
            (Add, add, AddAssign, add_assign, add_values),
            (Sub, sub, SubAssign, sub_assign, sub_values),
            (Mul, mul, MulAssign, mul_assign, mul_values),
            (Div, div, DivAssign, div_assign, div_values),
            (Rem, rem, RemAssign, rem_assign, rem_values)
        );
        impl ToBigInt for $prim {
            fn to_bigint(&self) -> Option<BigInt> {
                Some(BigInt::from(*self))
            }
        }
        impl TryFrom<&BigInt> for $prim {
            type Error = TryFromBigIntError<()>;
            fn try_from(value: &BigInt) -> Result<Self, Self::Error> {
                let magnitude = value
                    .magnitude
                    .to_double_limb()
                    .ok_or(TryFromBigIntError::new(()))?;
                let converted = if value.is_negative_value() {
                    0i128
                        .checked_sub_unsigned(magnitude)
                        .and_then(|negative| <$prim>::try_from(negative).ok())
                } else {
                    <$prim>::try_from(magnitude).ok()
                };
                converted.ok_or(TryFromBigIntError::new(()))
            }
        }
        impl TryFrom<BigInt> for $prim {
            type Error = TryFromBigIntError<BigInt>;
            fn try_from(value: BigInt) -> Result<Self, Self::Error> {
                <$prim>::try_from(&value).map_err(|_| TryFromBigIntError::new(value))
            }
        }
    )*};
}

integer_primitive!(
    i8, i16, i32, i64, isize, i128, u8, u16, u32, u64, usize, u128
);
forward_shift!(BigInt; i8, i16, i32, i64, isize, i128, u8, u16, u32, u64, usize, u128);
forward_pow!(BigInt; u8, u16, u32, u64, usize, u128);

impl From<BigUint> for BigInt {
    fn from(magnitude: BigUint) -> Self {
        Self::from_parts(false, magnitude)
    }
}

impl From<bool> for BigInt {
    fn from(value: bool) -> Self {
        Self::from_parts(false, BigUint::from(value))
    }
}

impl TryFrom<&BigInt> for BigUint {
    type Error = TryFromBigIntError<()>;
    fn try_from(value: &BigInt) -> Result<Self, Self::Error> {
        value.to_biguint().ok_or(TryFromBigIntError::new(()))
    }
}

impl TryFrom<BigInt> for BigUint {
    type Error = TryFromBigIntError<BigInt>;
    fn try_from(value: BigInt) -> Result<Self, Self::Error> {
        if value.is_negative_value() {
            Err(TryFromBigIntError::new(value))
        } else {
            Ok(value.magnitude)
        }
    }
}

impl crate::Signed for BigInt {
    fn abs(&self) -> Self {
        Self::from_parts(false, self.magnitude.clone())
    }
    fn abs_sub(&self, other: &Self) -> Self {
        if self <= other {
            Self::ZERO
        } else {
            self - other
        }
    }
    fn signum(&self) -> Self {
        match self.sign {
            Sign::Minus => Self::new_const(-1),
            Sign::NoSign => Self::ZERO,
            Sign::Plus => Self::ONE,
        }
    }
    fn is_positive(&self) -> bool {
        self.sign == Sign::Plus
    }
    fn is_negative(&self) -> bool {
        self.sign == Sign::Minus
    }
}

impl crate::Num for BigInt {
    type FromStrRadixErr = ParseBigIntError;
    fn from_str_radix(text: &str, radix: u32) -> Result<Self, ParseBigIntError> {
        let mut text = text;
        let sign = if let Some(tail) = text.strip_prefix('-') {
            if !tail.starts_with('+') {
                text = tail;
            }
            Sign::Minus
        } else {
            Sign::Plus
        };
        let magnitude = <BigUint as crate::Num>::from_str_radix(text, radix)?;
        Ok(Self::from_biguint(sign, magnitude))
    }
}

impl crate::FromPrimitive for BigInt {
    fn from_i128(value: i128) -> Option<Self> {
        Some(Self::from(value))
    }
    fn from_u128(value: u128) -> Option<Self> {
        Some(Self::from(value))
    }
    fn from_f64(value: f64) -> Option<Self> {
        crate::float::f64_to_natural(value)
            .map(|(negative, magnitude)| Self::from_parts(negative, magnitude))
    }
}

impl crate::Integer for BigInt {
    fn div_mod_floor(&self, other: &Self) -> (Self, Self) {
        self.div_mod_floor_values(other)
    }
    fn div_ceil(&self, other: &Self) -> Self {
        let (quotient, remainder) = self.div_rem_truncate(other);
        if !remainder.is_zero_value() && self.is_negative_value() == other.is_negative_value() {
            quotient + 1u32
        } else {
            quotient
        }
    }
    fn gcd(&self, other: &Self) -> Self {
        Self::from_parts(false, crate::gcd::gcd(&self.magnitude, &other.magnitude))
    }
    fn lcm(&self, other: &Self) -> Self {
        Self::from_parts(
            false,
            crate::Integer::lcm(&self.magnitude, &other.magnitude),
        )
    }
    fn is_multiple_of(&self, other: &Self) -> bool {
        crate::Integer::is_multiple_of(&self.magnitude, &other.magnitude)
    }
    fn is_even(&self) -> bool {
        crate::Integer::is_even(&self.magnitude)
    }
    fn div_rem(&self, other: &Self) -> (Self, Self) {
        self.div_rem_truncate(other)
    }
}

pub trait ToBigInt {
    fn to_bigint(&self) -> Option<BigInt>;
}

impl ToBigInt for BigInt {
    fn to_bigint(&self) -> Option<BigInt> {
        Some(self.clone())
    }
}

impl ToBigInt for BigUint {
    fn to_bigint(&self) -> Option<BigInt> {
        Some(BigInt::from(self.clone()))
    }
}

impl ToBigInt for f32 {
    fn to_bigint(&self) -> Option<BigInt> {
        <BigInt as crate::FromPrimitive>::from_f32(*self)
    }
}

impl ToBigInt for f64 {
    fn to_bigint(&self) -> Option<BigInt> {
        <BigInt as crate::FromPrimitive>::from_f64(*self)
    }
}
