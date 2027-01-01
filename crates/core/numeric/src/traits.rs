pub trait Zero: Sized {
    fn zero() -> Self;
    fn is_zero(&self) -> bool;
}

pub trait One: Sized {
    fn one() -> Self;
    fn is_one(&self) -> bool;
}

pub trait Signed: Sized {
    fn abs(&self) -> Self;
    fn abs_sub(&self, other: &Self) -> Self;
    fn signum(&self) -> Self;
    fn is_positive(&self) -> bool;
    fn is_negative(&self) -> bool;
}

pub trait Num: Sized {
    type FromStrRadixErr;
    fn from_str_radix(text: &str, radix: u32) -> Result<Self, Self::FromStrRadixErr>;
}

pub trait Pow<Exponent> {
    type Output;
    fn pow(self, exponent: Exponent) -> Self::Output;
}

pub trait PrimInt: Copy + Ord + Zero + One {
    fn min_value() -> Self;
    fn max_value() -> Self;
    fn to_be(self) -> Self;
    fn to_le(self) -> Self;
}

pub trait ToPrimitive {
    fn to_i128(&self) -> Option<i128>;
    fn to_u128(&self) -> Option<u128>;
    fn to_f32(&self) -> Option<f32>;
    fn to_f64(&self) -> Option<f64>;

    fn to_i8(&self) -> Option<i8> {
        self.to_i128().and_then(|v| i8::try_from(v).ok())
    }
    fn to_i16(&self) -> Option<i16> {
        self.to_i128().and_then(|v| i16::try_from(v).ok())
    }
    fn to_i32(&self) -> Option<i32> {
        self.to_i128().and_then(|v| i32::try_from(v).ok())
    }
    fn to_i64(&self) -> Option<i64> {
        self.to_i128().and_then(|v| i64::try_from(v).ok())
    }
    fn to_isize(&self) -> Option<isize> {
        self.to_i128().and_then(|v| isize::try_from(v).ok())
    }
    fn to_u8(&self) -> Option<u8> {
        self.to_u128().and_then(|v| u8::try_from(v).ok())
    }
    fn to_u16(&self) -> Option<u16> {
        self.to_u128().and_then(|v| u16::try_from(v).ok())
    }
    fn to_u32(&self) -> Option<u32> {
        self.to_u128().and_then(|v| u32::try_from(v).ok())
    }
    fn to_u64(&self) -> Option<u64> {
        self.to_u128().and_then(|v| u64::try_from(v).ok())
    }
    fn to_usize(&self) -> Option<usize> {
        self.to_u128().and_then(|v| usize::try_from(v).ok())
    }
}

pub trait FromPrimitive: Sized {
    fn from_i128(value: i128) -> Option<Self>;
    fn from_u128(value: u128) -> Option<Self>;
    fn from_f64(value: f64) -> Option<Self>;

    fn from_f32(value: f32) -> Option<Self> {
        Self::from_f64(f64::from(value))
    }
    fn from_i8(value: i8) -> Option<Self> {
        Self::from_i128(i128::from(value))
    }
    fn from_i16(value: i16) -> Option<Self> {
        Self::from_i128(i128::from(value))
    }
    fn from_i32(value: i32) -> Option<Self> {
        Self::from_i128(i128::from(value))
    }
    fn from_i64(value: i64) -> Option<Self> {
        Self::from_i128(i128::from(value))
    }
    fn from_isize(value: isize) -> Option<Self> {
        Self::from_i128(value as i128)
    }
    fn from_u8(value: u8) -> Option<Self> {
        Self::from_u128(u128::from(value))
    }
    fn from_u16(value: u16) -> Option<Self> {
        Self::from_u128(u128::from(value))
    }
    fn from_u32(value: u32) -> Option<Self> {
        Self::from_u128(u128::from(value))
    }
    fn from_u64(value: u64) -> Option<Self> {
        Self::from_u128(u128::from(value))
    }
    fn from_usize(value: usize) -> Option<Self> {
        Self::from_u128(value as u128)
    }
}

pub struct ExtendedGcd<T> {
    pub gcd: T,
    pub x: T,
    pub y: T,
}

pub trait Integer: Sized {
    fn div_mod_floor(&self, other: &Self) -> (Self, Self);
    fn div_ceil(&self, other: &Self) -> Self;
    fn gcd(&self, other: &Self) -> Self;
    fn lcm(&self, other: &Self) -> Self;
    fn is_multiple_of(&self, other: &Self) -> bool;
    fn is_even(&self) -> bool;
    fn div_rem(&self, other: &Self) -> (Self, Self);

    fn div_floor(&self, other: &Self) -> Self {
        self.div_mod_floor(other).0
    }
    fn mod_floor(&self, other: &Self) -> Self {
        self.div_mod_floor(other).1
    }
    fn is_odd(&self) -> bool {
        !self.is_even()
    }
}

fn float_to_i128(value: f64) -> Option<i128> {
    let min = i128::MIN as f64;
    let truncated = value.trunc();
    (truncated >= min && truncated < -min).then_some(truncated as i128)
}

fn float_to_u128(value: f64) -> Option<u128> {
    let truncated = value.trunc();
    (truncated >= 0.0 && truncated < 2f64.powi(128)).then_some(truncated as u128)
}

macro_rules! impl_zero_one {
    ($zero:expr, $one:expr; $($t:ty),*) => {$(
        impl Zero for $t {
            fn zero() -> Self {
                $zero
            }
            fn is_zero(&self) -> bool {
                *self == $zero
            }
        }
        impl One for $t {
            fn one() -> Self {
                $one
            }
            fn is_one(&self) -> bool {
                *self == $one
            }
        }
    )*};
}

impl_zero_one!(0, 1; i8, i16, i32, i64, i128, isize, u8, u16, u32, u64, u128, usize);
impl_zero_one!(0.0, 1.0; f32, f64);

macro_rules! primitive_integer {
    ($($t:ty),*) => {$(
        impl PrimInt for $t {
            fn min_value() -> Self {
                <$t>::MIN
            }
            fn max_value() -> Self {
                <$t>::MAX
            }
            fn to_be(self) -> Self {
                <$t>::to_be(self)
            }
            fn to_le(self) -> Self {
                <$t>::to_le(self)
            }
        }
        impl ToPrimitive for $t {
            fn to_i128(&self) -> Option<i128> {
                i128::try_from(*self).ok()
            }
            fn to_u128(&self) -> Option<u128> {
                u128::try_from(*self).ok()
            }
            fn to_f32(&self) -> Option<f32> {
                Some(*self as f32)
            }
            fn to_f64(&self) -> Option<f64> {
                Some(*self as f64)
            }
        }
        impl FromPrimitive for $t {
            fn from_i128(value: i128) -> Option<Self> {
                Self::try_from(value).ok()
            }
            fn from_u128(value: u128) -> Option<Self> {
                Self::try_from(value).ok()
            }
            fn from_f64(value: f64) -> Option<Self> {
                float_to_i128(value)
                    .and_then(Self::from_i128)
                    .or_else(|| float_to_u128(value).and_then(Self::from_u128))
            }
        }
    )*};
}

primitive_integer!(
    i8, i16, i32, i64, i128, isize, u8, u16, u32, u64, u128, usize
);

macro_rules! primitive_signed {
    ($($t:ty),*) => {$(
        impl Signed for $t {
            fn abs(&self) -> Self {
                if *self < 0 { -*self } else { *self }
            }
            fn abs_sub(&self, other: &Self) -> Self {
                if *self <= *other { 0 } else { *self - *other }
            }
            fn signum(&self) -> Self {
                <$t>::signum(*self)
            }
            fn is_positive(&self) -> bool {
                *self > 0
            }
            fn is_negative(&self) -> bool {
                *self < 0
            }
        }
    )*};
}

primitive_signed!(i8, i16, i32, i64, i128, isize);

macro_rules! primitive_float {
    ($($t:ty),*) => {$(
        impl Signed for $t {
            fn abs(&self) -> Self {
                <$t>::abs(*self)
            }
            fn abs_sub(&self, other: &Self) -> Self {
                if *self <= *other { 0.0 } else { *self - *other }
            }
            fn signum(&self) -> Self {
                <$t>::signum(*self)
            }
            fn is_positive(&self) -> bool {
                self.is_sign_positive()
            }
            fn is_negative(&self) -> bool {
                self.is_sign_negative()
            }
        }
        impl ToPrimitive for $t {
            fn to_i128(&self) -> Option<i128> {
                float_to_i128(f64::from(*self))
            }
            fn to_u128(&self) -> Option<u128> {
                float_to_u128(f64::from(*self))
            }
            fn to_f32(&self) -> Option<f32> {
                Some(*self as f32)
            }
            fn to_f64(&self) -> Option<f64> {
                Some(*self as f64)
            }
        }
        impl FromPrimitive for $t {
            fn from_i128(value: i128) -> Option<Self> {
                Some(value as $t)
            }
            fn from_u128(value: u128) -> Option<Self> {
                Some(value as $t)
            }
            fn from_f64(value: f64) -> Option<Self> {
                Some(value as $t)
            }
        }
    )*};
}

primitive_float!(f32, f64);
