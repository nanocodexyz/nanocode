use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::BigUint;
use crate::limbs::{self, DoubleLimb, LIMB_BITS, LIMB_BITS_U64, Limb};

const LEHMER_LEADING_BITS: u64 = LIMB_BITS_U64 - 2;

pub(crate) fn gcd(left: &BigUint, right: &BigUint) -> BigUint {
    if left.is_zero() {
        return right.clone();
    }
    if right.is_zero() {
        return left.clone();
    }
    if let (Some(a), Some(b)) = (left.to_double_limb(), right.to_double_limb()) {
        return BigUint::from_double_limb(gcd_double_limb(a, b));
    }
    let (mut larger, mut smaller) = match limbs::compare(left.limbs(), right.limbs()) {
        Ordering::Less => (right.limbs().to_vec(), left.limbs().to_vec()),
        _ => (left.limbs().to_vec(), right.limbs().to_vec()),
    };
    while !smaller.is_empty() {
        if larger.len() <= 2 {
            return BigUint::from_double_limb(gcd_double_limb(
                to_double_limb(&larger),
                to_double_limb(&smaller),
            ));
        }
        let cofactors = (larger.len() == smaller.len())
            .then(|| lehmer_cofactors(&larger, &smaller))
            .flatten();
        match cofactors {
            None => {
                let remainder = limbs::div_rem(&larger, &smaller).1;
                larger = core::mem::replace(&mut smaller, remainder);
            }
            Some(cofactors) => {
                apply_cofactors(&mut larger, &mut smaller, cofactors);
                if limbs::compare(&larger, &smaller) == Ordering::Less {
                    core::mem::swap(&mut larger, &mut smaller);
                }
            }
        }
    }
    BigUint::from_limbs(larger)
}

fn leading_bits(value: &[Limb], shift: u64) -> i64 {
    let index = (shift / LIMB_BITS_U64) as usize;
    let offset = (shift % LIMB_BITS_U64) as u32;
    let low = value.get(index).copied().unwrap_or(0);
    let high = value.get(index + 1).copied().unwrap_or(0);
    let leading =
        (((DoubleLimb::from(high) << LIMB_BITS) | DoubleLimb::from(low)) >> offset) as Limb;
    assert!(u64::from(leading.leading_zeros()) >= LIMB_BITS_U64 - LEHMER_LEADING_BITS);
    i64::try_from(leading).expect("the leading bits fit")
}

fn lehmer_cofactors(larger: &[Limb], smaller: &[Limb]) -> Option<[i64; 4]> {
    let shift = limbs::bits(larger) - LEHMER_LEADING_BITS;
    let (mut x, mut y) = (leading_bits(larger, shift), leading_bits(smaller, shift));
    let (mut a, mut b, mut c, mut d): (i64, i64, i64, i64) = (1, 0, 0, 1);
    while y + c != 0 && y + d != 0 {
        let quotient = (x + a) / (y + c);
        if quotient != (x + b) / (y + d) {
            break;
        }
        (a, c) = (c, a - quotient * c);
        (b, d) = (d, b - quotient * d);
        (x, y) = (y, x - quotient * y);
    }
    (b != 0).then_some([a, b, c, d])
}

fn apply_cofactors(larger: &mut Vec<Limb>, smaller: &mut Vec<Limb>, [a, b, c, d]: [i64; 4]) {
    assert_eq!(larger.len(), smaller.len());
    let (mut carry_larger, mut carry_smaller) = (0i128, 0i128);
    for (large, small) in larger.iter_mut().zip(smaller.iter_mut()) {
        let (lv, sv) = (i128::from(*large), i128::from(*small));
        let next_large = i128::from(a) * lv + i128::from(b) * sv + carry_larger;
        let next_small = i128::from(c) * lv + i128::from(d) * sv + carry_smaller;
        *large = next_large as Limb;
        *small = next_small as Limb;
        carry_larger = next_large >> LIMB_BITS;
        carry_smaller = next_small >> LIMB_BITS;
    }
    assert_eq!(carry_larger, 0);
    assert_eq!(carry_smaller, 0);
    limbs::normalize(larger);
    limbs::normalize(smaller);
}

fn to_double_limb(value: &[Limb]) -> DoubleLimb {
    value.iter().rev().fold(0, |wide, &limb| {
        (wide << LIMB_BITS) | DoubleLimb::from(limb)
    })
}

fn gcd_double_limb(mut a: DoubleLimb, mut b: DoubleLimb) -> DoubleLimb {
    if a == 0 {
        return b;
    }
    if b == 0 {
        return a;
    }
    let shift = (a | b).trailing_zeros();
    a >>= a.trailing_zeros();
    loop {
        b >>= b.trailing_zeros();
        if a > b {
            core::mem::swap(&mut a, &mut b);
        }
        b -= a;
        if b == 0 {
            return a << shift;
        }
    }
}
