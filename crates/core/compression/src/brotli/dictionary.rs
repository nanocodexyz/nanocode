use super::{DecodeError, low_mask};

const DICTIONARY: &[u8] = include_bytes!("dictionary.bin");
pub(super) const WORD_LENGTH_MIN: u32 = 4;
pub(super) const WORD_LENGTH_MAX: u32 = 24;
const WORD_COUNT_BITS: [u8; 25] = [
    0, 0, 0, 0, 10, 10, 11, 11, 10, 10, 10, 10, 10, 9, 9, 8, 7, 7, 8, 7, 7, 6, 6, 5, 5,
];
const WORD_OFFSETS: [usize; 26] = {
    let mut offsets = [0usize; 26];
    let mut len = 0;
    while len < 25 {
        let count = if WORD_COUNT_BITS[len] == 0 {
            0
        } else {
            1 << WORD_COUNT_BITS[len]
        };
        offsets[len + 1] = offsets[len] + len * count;
        len += 1;
    }
    offsets
};
const _: () = assert!(WORD_OFFSETS[25] == DICTIONARY.len());

const AFFIX_BYTES: &[u8] = b" s , e . the .com/\xc2\xa0 of  and  in  to \"\">\n] for  a  that .  with ' from  by . The  on  as  is ing \n\t:ed ( at ly =\" of the . This , not er al ='ful ive less est ize ous ";
const AFFIX_OFF: [u8; 51] = [
    0, 0, 1, 3, 5, 7, 8, 13, 18, 20, 24, 29, 33, 37, 38, 40, 41, 42, 47, 50, 56, 58, 64, 65, 71,
    75, 81, 85, 89, 93, 97, 99, 100, 103, 104, 108, 111, 113, 121, 128, 129, 134, 137, 140, 142,
    146, 150, 155, 159, 163, 167,
];

const TRANSFORMS: [u16; 121] = [
    0, 1, 2049, 192, 65, 6, 2048, 4097, 9, 64, 10, 256, 768, 6145, 3, 2113, 11, 12, 8193, 13, 5,
    14, 15, 896, 16, 17, 320, 832, 18, 19, 2112, 20, 10240, 2051, 384, 21, 22, 23, 24, 448, 512,
    12288, 960, 25, 128, 26, 27, 28, 1152, 797, 30, 31, 2068, 32, 704, 576, 1088, 33, 67, 1216, 34,
    35, 12297, 1024, 1280, 2115, 77, 10273, 129, 78, 36, 2053, 14336, 12325, 86, 38, 39, 10241, 97,
    69, 40, 2084, 41, 2177, 42, 2176, 43, 141, 84, 2081, 44, 2132, 45, 46, 150, 47, 2117, 142,
    2091, 103, 48, 133, 16384, 2087, 100, 164, 49, 131, 107, 2151, 2212, 2179, 167, 161, 148, 2181,
    171, 2196, 2148, 2219, 2155,
];

fn affix(id: u16) -> &'static [u8] {
    let i = usize::from(id);
    &AFFIX_BYTES[usize::from(AFFIX_OFF[i])..usize::from(AFFIX_OFF[i + 1])]
}

pub(super) fn word(length: u32, word_id: u32) -> Result<([u8; 38], u8), DecodeError> {
    let bits = u32::from(WORD_COUNT_BITS[length as usize]);
    let index = (u64::from(word_id) & low_mask(bits)) as usize;
    let &packed = TRANSFORMS
        .get((word_id >> bits) as usize)
        .ok_or(DecodeError::InvalidTransform)?;
    let (prefix, kind, suffix) = (affix(packed >> 11), (packed >> 6) & 31, affix(packed & 63));
    let start = WORD_OFFSETS[length as usize] + index * length as usize;
    let src = &DICTIONARY[start..start + length as usize];
    let body = match kind {
        3..=11 => &src[usize::from(kind - 2).min(src.len())..],
        12..=20 => &src[..src.len().saturating_sub(usize::from(kind - 11))],
        _ => src,
    };
    let mut bytes = [0u8; 38];
    let (p, b) = (prefix.len(), prefix.len() + body.len());
    let end = b + suffix.len();
    bytes[..p].copy_from_slice(prefix);
    bytes[p..b].copy_from_slice(body);
    if kind == 1 || kind == 2 {
        uppercase(&mut bytes[p..b], kind == 2);
    }
    bytes[b..end].copy_from_slice(suffix);
    Ok((bytes, end as u8))
}

fn uppercase(body: &mut [u8], all: bool) {
    let mut i = 0;
    while i < body.len() {
        let first = body[i];
        let step = if first < 0xc0 {
            if first.is_ascii_lowercase() {
                body[i] ^= 0x20;
            }
            1
        } else if first < 0xe0 {
            if let Some(byte) = body.get_mut(i + 1) {
                *byte ^= 0x20;
            }
            2
        } else {
            if let Some(byte) = body.get_mut(i + 2) {
                *byte ^= 0x05;
            }
            3
        };
        if !all {
            return;
        }
        i += step;
    }
}
