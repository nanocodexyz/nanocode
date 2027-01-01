use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

pub(crate) type Limb = u64;
pub(crate) type DoubleLimb = u128;
pub(crate) const LIMB_BITS: u32 = Limb::BITS;
pub(crate) const LIMB_BITS_U64: u64 = LIMB_BITS as u64;

const KARATSUBA_LIMBS_MIN: usize = 32;

pub(crate) fn trim(limbs: &[Limb]) -> &[Limb] {
    let mut length = limbs.len();
    while length > 0 && limbs[length - 1] == 0 {
        length -= 1;
    }
    &limbs[..length]
}

pub(crate) fn normalize(limbs: &mut Vec<Limb>) {
    while limbs.last() == Some(&0) {
        limbs.pop();
    }
}

pub(crate) fn compare(left: &[Limb], right: &[Limb]) -> Ordering {
    debug_assert!(left.last() != Some(&0));
    debug_assert!(right.last() != Some(&0));
    left.len()
        .cmp(&right.len())
        .then_with(|| left.iter().rev().cmp(right.iter().rev()))
}

pub(crate) fn add_assign(target: &mut [Limb], addend: &[Limb]) -> bool {
    assert!(target.len() >= addend.len());
    let mut carry = false;
    for (index, slot) in target.iter_mut().enumerate() {
        if index >= addend.len() && !carry {
            return false;
        }
        let (sum, c1) = slot.overflowing_add(addend.get(index).copied().unwrap_or(0));
        let (sum, c2) = sum.overflowing_add(Limb::from(carry));
        *slot = sum;
        carry = c1 | c2;
    }
    carry
}

pub(crate) fn sub_assign(target: &mut [Limb], subtrahend: &[Limb]) -> bool {
    assert!(target.len() >= subtrahend.len());
    let mut borrow = false;
    for (index, slot) in target.iter_mut().enumerate() {
        if index >= subtrahend.len() && !borrow {
            return false;
        }
        let (diff, b1) = slot.overflowing_sub(subtrahend.get(index).copied().unwrap_or(0));
        let (diff, b2) = diff.overflowing_sub(Limb::from(borrow));
        *slot = diff;
        borrow = b1 | b2;
    }
    borrow
}

pub(crate) fn add(left: &[Limb], right: &[Limb]) -> Vec<Limb> {
    let (long, short) = if left.len() >= right.len() {
        (left, right)
    } else {
        (right, left)
    };
    let mut sum = long.to_vec();
    if add_assign(&mut sum, short) {
        sum.push(1);
    }
    sum
}

pub(crate) fn sub(minuend: &[Limb], subtrahend: &[Limb]) -> Vec<Limb> {
    let mut difference = minuend.to_vec();
    assert!(!sub_assign(&mut difference, subtrahend));
    normalize(&mut difference);
    difference
}

pub(crate) fn mul_limb_add_assign(target: &mut Vec<Limb>, factor: Limb, addend: Limb) {
    let mut carry = addend;
    for slot in target.iter_mut() {
        let product = DoubleLimb::from(*slot) * DoubleLimb::from(factor) + DoubleLimb::from(carry);
        *slot = product as Limb;
        carry = (product >> LIMB_BITS) as Limb;
    }
    if carry != 0 {
        target.push(carry);
    }
}

fn add_mul_limb(target: &mut [Limb], source: &[Limb], factor: Limb) -> Limb {
    assert_eq!(target.len(), source.len());
    let mut carry: Limb = 0;
    for (slot, &value) in target.iter_mut().zip(source) {
        let product = DoubleLimb::from(value) * DoubleLimb::from(factor)
            + DoubleLimb::from(*slot)
            + DoubleLimb::from(carry);
        *slot = product as Limb;
        carry = (product >> LIMB_BITS) as Limb;
    }
    carry
}

fn sub_mul_limb(target: &mut [Limb], source: &[Limb], factor: Limb) -> Limb {
    assert_eq!(target.len(), source.len());
    let mut borrow: Limb = 0;
    for (slot, &value) in target.iter_mut().zip(source) {
        let product = DoubleLimb::from(value) * DoubleLimb::from(factor) + DoubleLimb::from(borrow);
        let (difference, underflow) = slot.overflowing_sub(product as Limb);
        *slot = difference;
        borrow = (product >> LIMB_BITS) as Limb + Limb::from(underflow);
    }
    borrow
}

pub(crate) fn mul(left: &[Limb], right: &[Limb]) -> Vec<Limb> {
    if left.is_empty() || right.is_empty() {
        return Vec::new();
    }
    let (long, short) = if left.len() >= right.len() {
        (left, right)
    } else {
        (right, left)
    };
    if short.len() == 1 {
        let mut product = long.to_vec();
        mul_limb_add_assign(&mut product, short[0], 0);
        normalize(&mut product);
        return product;
    }
    let mut product = vec![0; long.len() + short.len()];
    mul_into(&mut product, long, short);
    normalize(&mut product);
    product
}

pub(crate) fn square(value: &[Limb]) -> Vec<Limb> {
    mul(value, value)
}

fn mul_into(product: &mut [Limb], long: &[Limb], short: &[Limb]) {
    assert!(long.len() >= short.len());
    assert_eq!(product.len(), long.len() + short.len());
    let short = trim(short);
    if short.is_empty() {
        return;
    }
    let product = &mut product[..long.len() + short.len()];
    if short.len() < KARATSUBA_LIMBS_MIN {
        for (index, &factor) in short.iter().enumerate() {
            product[index + long.len()] =
                add_mul_limb(&mut product[index..index + long.len()], long, factor);
        }
    } else if long.len() >= 2 * short.len() {
        let mut partial = vec![0; 2 * short.len()];
        for (chunk_index, chunk) in long.chunks(short.len()).enumerate() {
            let partial = &mut partial[..chunk.len() + short.len()];
            partial.fill(0);
            mul_any_into(partial, chunk, short);
            assert!(!add_assign(
                &mut product[chunk_index * short.len()..],
                trim(partial)
            ));
        }
    } else {
        mul_karatsuba(product, long, short);
    }
}

fn mul_karatsuba(product: &mut [Limb], long: &[Limb], short: &[Limb]) {
    let split = long.len() / 2;
    assert!(short.len() > split);
    let (long_low, long_high) = long.split_at(split);
    let (short_low, short_high) = short.split_at(split);
    let (long_low, short_low) = (trim(long_low), trim(short_low));
    {
        let (low_product, high_product) = product.split_at_mut(2 * split);
        mul_any_into(
            &mut low_product[..long_low.len() + short_low.len()],
            long_low,
            short_low,
        );
        mul_any_into(high_product, long_high, short_high);
    }
    let (long_sum, short_sum) = (add(long_low, long_high), add(short_low, short_high));
    let mut middle = mul(trim(&long_sum), trim(&short_sum));
    assert!(!sub_assign(&mut middle, trim(&product[..2 * split])));
    assert!(!sub_assign(&mut middle, trim(&product[2 * split..])));
    assert!(!add_assign(&mut product[split..], trim(&middle)));
}

fn mul_any_into(product: &mut [Limb], left: &[Limb], right: &[Limb]) {
    if left.is_empty() || right.is_empty() {
        return;
    }
    if left.len() >= right.len() {
        mul_into(product, left, right);
    } else {
        mul_into(product, right, left);
    }
}

pub(crate) fn shl(value: &[Limb], bits: u64) -> Vec<Limb> {
    if value.is_empty() {
        return Vec::new();
    }
    let limb_shift = usize::try_from(bits / LIMB_BITS_U64).expect("shift fits in memory");
    let bit_shift = (bits % LIMB_BITS_U64) as u32;
    let mut shifted = Vec::with_capacity(limb_shift + value.len() + 1);
    shifted.resize(limb_shift, 0);
    if bit_shift == 0 {
        shifted.extend_from_slice(value);
        return shifted;
    }
    let mut carry: Limb = 0;
    for &limb in value {
        shifted.push((limb << bit_shift) | carry);
        carry = limb >> (LIMB_BITS - bit_shift);
    }
    if carry != 0 {
        shifted.push(carry);
    }
    shifted
}

pub(crate) fn shr(value: &[Limb], bits: u64) -> Vec<Limb> {
    let limb_shift = bits / LIMB_BITS_U64;
    if limb_shift >= value.len() as u64 {
        return Vec::new();
    }
    let mut shifted = value[limb_shift as usize..].to_vec();
    shr_in_place(&mut shifted, (bits % LIMB_BITS_U64) as u32);
    normalize(&mut shifted);
    shifted
}

pub(crate) fn bits(value: &[Limb]) -> u64 {
    match value.last() {
        None => 0,
        Some(&top) => (value.len() as u64) * LIMB_BITS_U64 - u64::from(top.leading_zeros()),
    }
}

pub(crate) fn bit(value: &[Limb], index: u64) -> bool {
    let limb = index / LIMB_BITS_U64;
    limb < value.len() as u64 && (value[limb as usize] >> (index % LIMB_BITS_U64)) & 1 == 1
}

pub(crate) fn trailing_zeros(value: &[Limb]) -> Option<u64> {
    let index = value.iter().position(|&limb| limb != 0)?;
    Some(index as u64 * LIMB_BITS_U64 + u64::from(value[index].trailing_zeros()))
}

#[derive(Clone, Copy)]
pub(crate) struct LimbDivisor {
    normalized: Limb,
    shift: u32,
    reciprocal: Limb,
}

impl LimbDivisor {
    pub(crate) fn new(divisor: Limb) -> Self {
        assert!(divisor != 0, "division by zero");
        let shift = divisor.leading_zeros();
        let normalized = divisor << shift;
        let numerator = (DoubleLimb::from(!normalized) << LIMB_BITS) | DoubleLimb::from(Limb::MAX);
        Self {
            normalized,
            shift,
            reciprocal: (numerator / DoubleLimb::from(normalized)) as Limb,
        }
    }

    fn divide_normalized(&self, high: Limb, low: Limb) -> (Limb, Limb) {
        debug_assert!(high < self.normalized);
        let product = DoubleLimb::from(self.reciprocal) * DoubleLimb::from(high)
            + ((DoubleLimb::from(high) << LIMB_BITS) | DoubleLimb::from(low));
        let mut quotient = ((product >> LIMB_BITS) as Limb).wrapping_add(1);
        let quotient_low = product as Limb;
        let mut remainder = low.wrapping_sub(quotient.wrapping_mul(self.normalized));
        if remainder > quotient_low {
            quotient = quotient.wrapping_sub(1);
            remainder = remainder.wrapping_add(self.normalized);
        }
        if remainder >= self.normalized {
            quotient += 1;
            remainder -= self.normalized;
        }
        (quotient, remainder)
    }

    fn step(&self, remainder: Limb, limb: Limb) -> (Limb, Limb) {
        if self.shift == 0 {
            return self.divide_normalized(remainder, limb);
        }
        let high = (remainder << self.shift) | (limb >> (LIMB_BITS - self.shift));
        let (quotient, scaled) = self.divide_normalized(high, limb << self.shift);
        (quotient, scaled >> self.shift)
    }
}

pub(crate) fn div_rem_limb_in_place_with(value: &mut Vec<Limb>, divisor: &LimbDivisor) -> Limb {
    let mut remainder: Limb = 0;
    for slot in value.iter_mut().rev() {
        let (quotient, next) = divisor.step(remainder, *slot);
        *slot = quotient;
        remainder = next;
    }
    normalize(value);
    remainder
}

pub(crate) fn rem_limb(dividend: &[Limb], divisor: Limb) -> Limb {
    let divisor = LimbDivisor::new(divisor);
    dividend
        .iter()
        .rev()
        .fold(0, |remainder, &limb| divisor.step(remainder, limb).1)
}

pub(crate) fn div_rem(dividend: &[Limb], divisor: &[Limb]) -> (Vec<Limb>, Vec<Limb>) {
    assert!(!divisor.is_empty());
    if compare(dividend, divisor) == Ordering::Less {
        return (Vec::new(), dividend.to_vec());
    }
    if divisor.len() == 1 {
        let mut quotient = dividend.to_vec();
        let rem = div_rem_limb_in_place_with(&mut quotient, &LimbDivisor::new(divisor[0]));
        return (quotient, if rem == 0 { Vec::new() } else { vec![rem] });
    }
    div_rem_knuth(dividend, divisor)
}

fn div_rem_knuth(dividend: &[Limb], divisor: &[Limb]) -> (Vec<Limb>, Vec<Limb>) {
    let shift = divisor[divisor.len() - 1].leading_zeros();
    let shifted_divisor;
    let normalized_divisor: &[Limb] = if shift == 0 {
        divisor
    } else {
        shifted_divisor = shl(divisor, u64::from(shift));
        &shifted_divisor
    };
    let mut remainder = shl(dividend, u64::from(shift));
    if remainder.len() == dividend.len() {
        remainder.push(0);
    }
    let divisor_length = normalized_divisor.len();
    let quotient_length = dividend.len() - divisor_length + 1;
    let mut quotient = vec![0; quotient_length];
    let divisor_top = normalized_divisor[divisor_length - 1];
    let divisor_top_wide = DoubleLimb::from(divisor_top);
    let top_divisor = LimbDivisor::new(divisor_top);
    let divisor_next = DoubleLimb::from(normalized_divisor[divisor_length - 2]);
    let base = DoubleLimb::from(Limb::MAX) + 1;
    for position in (0..quotient_length).rev() {
        let top = remainder[position + divisor_length];
        let next = remainder[position + divisor_length - 1];
        let low = remainder[position + divisor_length - 2];
        let (mut est, mut est_rem) = if top >= divisor_top {
            let num = (DoubleLimb::from(top) << LIMB_BITS) | DoubleLimb::from(next);
            let max = DoubleLimb::from(Limb::MAX);
            (max, num - max * divisor_top_wide)
        } else {
            let (q, r) = top_divisor.divide_normalized(top, next);
            (DoubleLimb::from(q), DoubleLimb::from(r))
        };
        while est_rem < base
            && est * divisor_next > ((est_rem << LIMB_BITS) | DoubleLimb::from(low))
        {
            est -= 1;
            est_rem += divisor_top_wide;
        }
        let mut estimate = est as Limb;
        let (low_win, high_win) =
            remainder[position..position + divisor_length + 1].split_at_mut(divisor_length);
        let borrow = sub_mul_limb(low_win, normalized_divisor, estimate);
        let (difference, underflow) = high_win[0].overflowing_sub(borrow);
        high_win[0] = difference;
        if underflow {
            estimate -= 1;
            let carry = add_assign(low_win, normalized_divisor);
            high_win[0] = high_win[0].wrapping_add(Limb::from(carry));
        }
        quotient[position] = estimate;
    }
    normalize(&mut quotient);
    remainder.truncate(divisor_length);
    shr_in_place(&mut remainder, shift);
    normalize(&mut remainder);
    (quotient, remainder)
}

fn shr_in_place(value: &mut [Limb], shift: u32) {
    if shift == 0 {
        return;
    }
    let length = value.len();
    for index in 0..length {
        let high = if index + 1 < length {
            value[index + 1] << (LIMB_BITS - shift)
        } else {
            0
        };
        value[index] = (value[index] >> shift) | high;
    }
}

pub(crate) fn twos_complement_in_place(limbs: &mut [Limb]) {
    let mut carry = true;
    for slot in limbs.iter_mut() {
        let (value, overflow) = (!*slot).overflowing_add(Limb::from(carry));
        *slot = value;
        carry = overflow;
    }
}
