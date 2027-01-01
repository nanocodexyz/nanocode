use core::fmt;
use core::ops::{Add, AddAssign, Div, DivAssign, Mul, MulAssign, Neg, Sub, SubAssign};

#[derive(PartialEq, Copy, Clone, Debug, Default)]
pub struct Complex<T> {
    pub re: T,
    pub im: T,
}

pub type Complex64 = Complex<f64>;

impl<T> Complex<T> {
    pub const fn new(re: T, im: T) -> Self {
        Self { re, im }
    }
}

impl Complex<f64> {
    pub fn norm_sqr(&self) -> f64 {
        self.re * self.re + self.im * self.im
    }

    pub fn conj(&self) -> Self {
        Self::new(self.re, -self.im)
    }

    pub fn inv(&self) -> Self {
        let norm_sqr = self.norm_sqr();
        Self::new(self.re / norm_sqr, -self.im / norm_sqr)
    }

    pub fn scale(&self, factor: f64) -> Self {
        Self::new(self.re * factor, self.im * factor)
    }

    pub fn unscale(&self, divisor: f64) -> Self {
        Self::new(self.re / divisor, self.im / divisor)
    }

    pub fn norm(self) -> f64 {
        self.re.hypot(self.im)
    }

    pub fn arg(self) -> f64 {
        self.im.atan2(self.re)
    }

    pub fn to_polar(self) -> (f64, f64) {
        (self.norm(), self.arg())
    }

    pub fn from_polar(radius: f64, angle: f64) -> Self {
        Self::new(radius * angle.cos(), radius * angle.sin())
    }

    pub fn exp(self) -> Self {
        let Self { re, mut im } = self;
        if re.is_infinite() {
            if re < 0.0 {
                if !im.is_finite() {
                    return Self::new(0.0, 0.0);
                }
            } else if im == 0.0 || !im.is_finite() {
                if im.is_infinite() {
                    im = f64::NAN;
                }
                return Self::new(re, im);
            }
        } else if re.is_nan() && im == 0.0 {
            return self;
        }
        Self::from_polar(re.exp(), im)
    }

    pub fn ln(self) -> Self {
        let (radius, angle) = self.to_polar();
        Self::new(radius.ln(), angle)
    }

    pub fn powf(self, exponent: f64) -> Self {
        if exponent == 0.0 {
            return Self::new(1.0, 0.0);
        }
        let (radius, angle) = self.to_polar();
        Self::from_polar(radius.powf(exponent), angle * exponent)
    }

    pub fn powc(self, exponent: Self) -> Self {
        if exponent.re == 0.0 && exponent.im == 0.0 {
            return Self::new(1.0, 0.0);
        }
        (exponent * self.ln()).exp()
    }

    pub fn powi(&self, exponent: i32) -> Self {
        if exponent < 0 {
            self.inv().powu(exponent.wrapping_neg() as u32)
        } else {
            self.powu(exponent as u32)
        }
    }

    pub fn powu(&self, mut exponent: u32) -> Self {
        if exponent == 0 {
            return Self::new(1.0, 0.0);
        }
        let mut base = *self;
        while exponent & 1 == 0 {
            base *= base;
            exponent >>= 1;
        }
        if exponent == 1 {
            return base;
        }
        let mut accumulator = base;
        while exponent > 1 {
            exponent >>= 1;
            base *= base;
            if exponent & 1 == 1 {
                accumulator *= base;
            }
        }
        accumulator
    }

    pub const fn is_nan(self) -> bool {
        self.re.is_nan() || self.im.is_nan()
    }

    pub const fn is_infinite(self) -> bool {
        !self.is_nan() && (self.re.is_infinite() || self.im.is_infinite())
    }

    pub const fn is_finite(self) -> bool {
        self.re.is_finite() && self.im.is_finite()
    }
}

impl From<f64> for Complex<f64> {
    fn from(re: f64) -> Self {
        Self::new(re, 0.0)
    }
}

impl Neg for Complex<f64> {
    type Output = Self;

    fn neg(self) -> Self {
        Self::new(-self.re, -self.im)
    }
}

impl Neg for &Complex<f64> {
    type Output = Complex<f64>;

    fn neg(self) -> Complex<f64> {
        -*self
    }
}

macro_rules! complex_op {
    ($trait:ident, $method:ident, $lhs:ty, $rhs:ty, |$a:ident, $b:ident| $body:expr) => {
        impl $trait<$rhs> for $lhs {
            type Output = Complex<f64>;

            fn $method(self, $b: $rhs) -> Complex<f64> {
                let $a = self;
                $body
            }
        }
    };
}

complex_op!(Add, add, Complex<f64>, Complex<f64>, |a, b| Complex::new(
    a.re + b.re,
    a.im + b.im
));
complex_op!(Sub, sub, Complex<f64>, Complex<f64>, |a, b| Complex::new(
    a.re - b.re,
    a.im - b.im
));
complex_op!(Mul, mul, Complex<f64>, Complex<f64>, |a, b| Complex::new(
    a.re * b.re - a.im * b.im,
    a.re * b.im + a.im * b.re
));
complex_op!(Div, div, Complex<f64>, Complex<f64>, |a, b| {
    let n = b.norm_sqr();
    Complex::new(
        (a.re * b.re + a.im * b.im) / n,
        (a.im * b.re - a.re * b.im) / n,
    )
});

complex_op!(Add, add, Complex<f64>, f64, |a, b| Complex::new(
    a.re + b,
    a.im
));
complex_op!(Sub, sub, Complex<f64>, f64, |a, b| Complex::new(
    a.re - b,
    a.im
));
complex_op!(Mul, mul, Complex<f64>, f64, |a, b| a.scale(b));
complex_op!(Div, div, Complex<f64>, f64, |a, b| a.unscale(b));

complex_op!(Add, add, f64, Complex<f64>, |a, b| Complex::new(
    a + b.re,
    b.im
));
complex_op!(Sub, sub, f64, Complex<f64>, |a, b| Complex::new(
    a - b.re,
    0.0 - b.im
));
complex_op!(Mul, mul, f64, Complex<f64>, |a, b| b.scale(a));
complex_op!(Div, div, f64, Complex<f64>, |a, b| {
    let n = b.norm_sqr();
    Complex::new(a * b.re / n, 0.0 - a * b.im / n)
});

macro_rules! complex_assign {
    ($(($trait:ident, $method:ident, $op:tt)),*) => {$(
        impl $trait for Complex<f64> {
            fn $method(&mut self, other: Self) {
                *self = *self $op other;
            }
        }
    )*};
}

complex_assign!(
    (AddAssign, add_assign, +),
    (SubAssign, sub_assign, -),
    (MulAssign, mul_assign, *),
    (DivAssign, div_assign, /)
);

impl crate::Zero for Complex<f64> {
    fn zero() -> Self {
        Self::new(0.0, 0.0)
    }

    fn is_zero(&self) -> bool {
        self.re == 0.0 && self.im == 0.0
    }
}

impl crate::One for Complex<f64> {
    fn one() -> Self {
        Self::new(1.0, 0.0)
    }

    fn is_one(&self) -> bool {
        self.re == 1.0 && self.im == 0.0
    }
}

impl fmt::Display for Complex<f64> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (real_neg, im_neg) = (self.re < 0.0, self.im < 0.0);
        let real = if real_neg { 0.0 - self.re } else { self.re };
        let imag = if im_neg { 0.0 - self.im } else { self.im };
        let sign = if real_neg {
            "-"
        } else if f.sign_plus() {
            "+"
        } else {
            ""
        };
        let between = if im_neg { "-" } else { "+" };
        let text = match f.precision() {
            Some(p) => alloc::format!("{sign}{real:.p$}{between}{imag:.p$}i"),
            None => alloc::format!("{sign}{real}{between}{imag}i"),
        };
        match f.width() {
            Some(w) => write!(f, "{text: >w$}"),
            None => f.write_str(&text),
        }
    }
}
