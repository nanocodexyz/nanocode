use alloc::string::String;
use alloc::vec::Vec;

use crate::ParseBigIntError;
use crate::limbs::{self, LIMB_BITS, LIMB_BITS_U64, Limb};

const RADIX_MIN: u32 = 2;
const RADIX_MAX: u32 = 36;
const DIVIDE_AND_CONQUER_LIMBS_MIN: usize = 32;
const PARSE_DIVIDE_AND_CONQUER_CHUNKS_MIN: usize = 1024;
const DECIMAL_RADIX: Limb = 10;
const DIGITS: &[u8; RADIX_MAX as usize] = b"0123456789abcdefghijklmnopqrstuvwxyz";

#[derive(Clone, Copy)]
struct Chunking {
    radix: Limb,
    digits_per_limb: usize,
    limb_base: Limb,
}

impl Chunking {
    fn new(radix: u32) -> Self {
        assert!(
            (RADIX_MIN..=RADIX_MAX).contains(&radix),
            "base out of range"
        );
        let radix = Limb::from(radix);
        let (mut digits_per_limb, mut limb_base) = (1, radix);
        while let Some(next) = limb_base.checked_mul(radix) {
            limb_base = next;
            digits_per_limb += 1;
        }
        Self {
            radix,
            digits_per_limb,
            limb_base,
        }
    }
}

fn build_powers(base: Limb, mut keep_going: impl FnMut(&[Vec<Limb>]) -> bool) -> Vec<Vec<Limb>> {
    let mut powers = alloc::vec![alloc::vec![base]];
    while keep_going(&powers) {
        powers.push(limbs::square(&powers[powers.len() - 1]));
    }
    powers
}

pub(crate) fn to_string(value: &[Limb], radix: u32) -> String {
    to_digits(value, radix)
        .into_iter()
        .map(|digit| char::from(DIGITS[usize::from(digit)]))
        .collect()
}

pub(crate) fn to_digits(value: &[Limb], radix: u32) -> Vec<u8> {
    assert!(
        (RADIX_MIN..=RADIX_MAX).contains(&radix),
        "base out of range"
    );
    if value.is_empty() {
        return alloc::vec![0];
    }
    if radix.is_power_of_two() {
        return to_digits_power_of_two(value, radix.trailing_zeros());
    }
    let chunking = Chunking::new(radix);
    let mut digits = Vec::new();
    if value.len() < DIVIDE_AND_CONQUER_LIMBS_MIN {
        write_digits_simple(value, chunking, &mut digits, None);
        return digits;
    }
    let powers = build_powers(chunking.limb_base, |p| {
        2 * p[p.len() - 1].len() <= value.len()
    });
    write_digits_recursive(value, chunking, &powers, &mut digits, None);
    digits
}

fn to_digits_power_of_two(value: &[Limb], bits_per_digit: u32) -> Vec<u8> {
    let bits_per_digit = u64::from(bits_per_digit);
    let count = limbs::bits(value).div_ceil(bits_per_digit);
    let mask: Limb = (1 << bits_per_digit) - 1;
    let mut digits = Vec::with_capacity(count as usize);
    for index in (0..count).rev() {
        let start = index * bits_per_digit;
        let limb_index = (start / LIMB_BITS_U64) as usize;
        let offset = start % LIMB_BITS_U64;
        let mut digit = value[limb_index] >> offset;
        if offset + bits_per_digit > LIMB_BITS_U64
            && let Some(&next) = value.get(limb_index + 1)
        {
            digit |= next << (LIMB_BITS_U64 - offset);
        }
        digits.push((digit & mask) as u8);
    }
    digits
}

#[inline(always)]
fn push_chunk_digits(digits: &mut Vec<u8>, mut chunk: Limb, count: usize, radix: Limb) {
    let mut written = 0;
    while chunk != 0 || written < count {
        digits.push((chunk % radix) as u8);
        chunk /= radix;
        written += 1;
    }
}

fn write_digits_simple(
    value: &[Limb],
    chunking: Chunking,
    digits: &mut Vec<u8>,
    width: Option<usize>,
) {
    let start = digits.len();
    let divisor = limbs::LimbDivisor::new(chunking.limb_base);
    let mut rest = value.to_vec();
    while !rest.is_empty() {
        let chunk = limbs::div_rem_limb_in_place_with(&mut rest, &divisor);
        let count = if rest.is_empty() && width.is_none() {
            0
        } else {
            chunking.digits_per_limb
        };
        if chunking.radix == DECIMAL_RADIX {
            push_chunk_digits(digits, chunk, count, DECIMAL_RADIX);
        } else {
            push_chunk_digits(digits, chunk, count, chunking.radix);
        }
    }
    if let Some(width) = width {
        assert!(digits.len() - start <= width);
        digits.resize(start + width, 0);
    }
    digits[start..].reverse();
}

fn write_digits_recursive(
    value: &[Limb],
    chunking: Chunking,
    powers: &[Vec<Limb>],
    digits: &mut Vec<u8>,
    width: Option<usize>,
) {
    if value.len() < DIVIDE_AND_CONQUER_LIMBS_MIN {
        if value.is_empty() {
            if let Some(width) = width {
                digits.resize(digits.len() + width, 0);
            }
            return;
        }
        write_digits_simple(value, chunking, digits, width);
        return;
    }
    let mut level = powers.len() - 1;
    while level > 0 && 2 * powers[level].len() > value.len() + 1 {
        level -= 1;
    }
    let low_width = chunking.digits_per_limb << level;
    let (high, low) = limbs::div_rem(value, &powers[level]);
    let high_width = width.map(|w| w.checked_sub(low_width).expect("width fits"));
    write_digits_recursive(&high, chunking, powers, digits, high_width);
    write_digits_recursive(&low, chunking, powers, digits, Some(low_width));
}

pub(crate) fn parse_natural(text: &str, radix: u32) -> Result<Vec<Limb>, ParseBigIntError> {
    assert!(
        (RADIX_MIN..=RADIX_MAX).contains(&radix),
        "base out of range"
    );
    let text = match text.strip_prefix('+') {
        Some(tail) if !tail.starts_with('+') => tail,
        _ => text,
    };
    if text.is_empty() {
        return Err(ParseBigIntError::empty());
    }
    if text.starts_with('_') {
        return Err(ParseBigIntError::invalid());
    }
    let mut digits = Vec::with_capacity(text.len());
    for byte in text.bytes() {
        if byte == b'_' {
            continue;
        }
        let digit = char::from(byte)
            .to_digit(radix)
            .ok_or_else(ParseBigIntError::invalid)?;
        digits.push(digit as u8);
    }
    if digits.is_empty() {
        return Err(ParseBigIntError::invalid());
    }
    Ok(from_digits(&digits, radix))
}

pub(crate) fn from_digits(digits: &[u8], radix: u32) -> Vec<Limb> {
    if radix.is_power_of_two() {
        return from_digits_power_of_two(digits, radix.trailing_zeros());
    }
    let chunking = Chunking::new(radix);
    if digits.len().div_ceil(chunking.digits_per_limb) < PARSE_DIVIDE_AND_CONQUER_CHUNKS_MIN {
        return from_digits_simple(digits, chunking);
    }
    let powers = build_powers(chunking.limb_base, |p| {
        (chunking.digits_per_limb << p.len()) < digits.len()
    });
    from_digits_recursive(digits, chunking, &powers)
}

fn from_digits_power_of_two(digits: &[u8], bits_per_digit: u32) -> Vec<Limb> {
    let mut out =
        alloc::vec![0; (digits.len() * bits_per_digit as usize).div_ceil(LIMB_BITS as usize)];
    for (index, &digit) in digits.iter().rev().enumerate() {
        let start = index as u64 * u64::from(bits_per_digit);
        let limb_index = (start / LIMB_BITS_U64) as usize;
        let offset = start % LIMB_BITS_U64;
        let digit = Limb::from(digit);
        out[limb_index] |= digit << offset;
        if offset + u64::from(bits_per_digit) > LIMB_BITS_U64 {
            out[limb_index + 1] |= digit >> (LIMB_BITS_U64 - offset);
        }
    }
    limbs::normalize(&mut out);
    out
}

fn chunk_value(digits: &[u8], radix: Limb) -> Limb {
    digits
        .iter()
        .fold(0, |value, &digit| value * radix + Limb::from(digit))
}

fn from_digits_simple(digits: &[u8], chunking: Chunking) -> Vec<Limb> {
    let first = match digits.len() % chunking.digits_per_limb {
        0 => chunking.digits_per_limb.min(digits.len()),
        partial => partial,
    };
    let mut value = Vec::with_capacity(digits.len().div_ceil(chunking.digits_per_limb));
    let (head, tail) = digits.split_at(first);
    let head_value = chunk_value(head, chunking.radix);
    if head_value != 0 {
        value.push(head_value);
    }
    for chunk in tail.chunks(chunking.digits_per_limb) {
        let addend = chunk_value(chunk, chunking.radix);
        if value.is_empty() {
            if addend != 0 {
                value.push(addend);
            }
        } else {
            limbs::mul_limb_add_assign(&mut value, chunking.limb_base, addend);
        }
    }
    value
}

fn from_digits_recursive(digits: &[u8], chunking: Chunking, powers: &[Vec<Limb>]) -> Vec<Limb> {
    if digits.len().div_ceil(chunking.digits_per_limb) < PARSE_DIVIDE_AND_CONQUER_CHUNKS_MIN {
        return from_digits_simple(digits, chunking);
    }
    let mut level = powers.len() - 1;
    while (chunking.digits_per_limb << level) >= digits.len() {
        level -= 1;
    }
    let (high_digits, low_digits) =
        digits.split_at(digits.len() - (chunking.digits_per_limb << level));
    let high = from_digits_recursive(high_digits, chunking, powers);
    let low = from_digits_recursive(low_digits, chunking, powers);
    let mut value = limbs::mul(&high, &powers[level]);
    if value.len() < low.len() {
        value.resize(low.len(), 0);
    }
    if limbs::add_assign(&mut value, &low) {
        value.push(1);
    }
    limbs::normalize(&mut value);
    value
}
