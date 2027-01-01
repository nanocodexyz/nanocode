use alloc::vec::Vec;
use core::fmt;

const MIN_MATCH: usize = 4;
const LAST_LITERALS: usize = 5;
const MF_LIMIT: usize = 12;
const DISTANCE_MAX: usize = u16::MAX as usize;
const TABLE_SIZE: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lz4Error {
    MissingSizePrefix,
    ExpectedAnotherByte,
    LiteralOutOfBounds,
    OffsetZero,
    OffsetOutOfBounds,
    OutputOverflow,
    SizeMismatch { expected: usize, actual: usize },
}

impl fmt::Display for Lz4Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSizePrefix => formatter.write_str("the input has no 4-byte size prefix"),
            Self::ExpectedAnotherByte => formatter.write_str("expected another byte, found none"),
            Self::LiteralOutOfBounds => {
                formatter.write_str("literal is out of bounds of the input")
            }
            Self::OffsetZero => formatter.write_str("0 is not a valid match offset"),
            Self::OffsetOutOfBounds => formatter
                .write_str("the offset to copy is not contained in the decompressed buffer"),
            Self::OutputOverflow => {
                formatter.write_str("the decompressed data is longer than its size prefix")
            }
            Self::SizeMismatch { expected, actual } => write!(
                formatter,
                "the size prefix says {expected} bytes but {actual} were decompressed"
            ),
        }
    }
}

fn hash_at(input: &[u8], pos: usize, five_byte: bool) -> usize {
    if five_byte {
        let word = u64::from_le_bytes(input[pos..pos + 8].try_into().unwrap());
        (((word << 24).wrapping_mul(889_523_592_379) >> 48) >> 4) as usize
    } else {
        let word = u32::from_le_bytes(input[pos..pos + 4].try_into().unwrap());
        ((word.wrapping_mul(2_654_435_761) >> 16) >> 4) as usize
    }
}

pub fn compress_with_size(input: &[u8]) -> Vec<u8> {
    let size = u32::try_from(input.len()).expect("an LZ4 block with a size prefix is under 4 GiB");
    let bound = 24 + input.len() + input.len() / 10;
    let mut output = Vec::with_capacity(bound);
    output.extend_from_slice(&size.to_le_bytes());
    compress_block(input, &mut output);
    output
}

fn compress_block(input: &[u8], output: &mut Vec<u8>) {
    if input.len() <= MF_LIMIT {
        write_literals(output, input, 0);
        return;
    }
    let five_byte = input.len() >= DISTANCE_MAX;
    let mut table = alloc::vec![0usize; TABLE_SIZE];
    let search_end = input.len() - MF_LIMIT;
    let match_end = input.len() - (LAST_LITERALS + 1);
    let mut literal_start = 0;
    let mut cursor = 1;
    loop {
        let mut misses = 1usize << 5;
        let mut next = cursor;
        let found = loop {
            let pos = next;
            next += misses >> 5;
            misses += 1;
            if pos > search_end {
                break None;
            }
            let slot = hash_at(input, pos, five_byte);
            let candidate = table[slot];
            table[slot] = pos;
            if pos - candidate <= DISTANCE_MAX
                && input[candidate..candidate + MIN_MATCH] == input[pos..pos + MIN_MATCH]
            {
                break Some((pos, candidate));
            }
        };
        let Some((mut start, mut candidate)) = found else {
            write_literals(output, &input[literal_start..], 0);
            return;
        };
        while candidate > 0 && start > literal_start && input[start - 1] == input[candidate - 1] {
            start -= 1;
            candidate -= 1;
        }
        let offset = start - candidate;
        let extra = common_prefix(
            &input[start + MIN_MATCH..match_end],
            &input[candidate + MIN_MATCH..],
        );
        cursor = start + MIN_MATCH + extra;
        table[hash_at(input, cursor - 2, five_byte)] = cursor - 2;
        write_literals(output, &input[literal_start..start], extra.min(15));
        output.extend_from_slice(&(offset as u16).to_le_bytes());
        if extra >= 15 {
            write_length(output, extra - 15);
        }
        literal_start = cursor;
    }
}

fn common_prefix(left: &[u8], right: &[u8]) -> usize {
    let mut count = 0;
    for (l, r) in left.as_chunks::<8>().0.iter().zip(right.as_chunks::<8>().0) {
        let diff = u64::from_le_bytes(*l) ^ u64::from_le_bytes(*r);
        if diff != 0 {
            return count + (diff.trailing_zeros() / 8) as usize;
        }
        count += 8;
    }
    count
        + left[count..]
            .iter()
            .zip(&right[count..])
            .take_while(|(a, b)| a == b)
            .count()
}

fn write_literals(output: &mut Vec<u8>, literals: &[u8], match_nibble: usize) {
    output.push(((literals.len().min(15) as u8) << 4) | (match_nibble as u8));
    if literals.len() >= 15 {
        write_length(output, literals.len() - 15);
    }
    output.extend_from_slice(literals);
}

fn write_length(output: &mut Vec<u8>, mut length: usize) {
    while length >= 255 {
        length -= 255;
        output.push(255);
    }
    output.push(length as u8);
}

pub fn decompress_with_size(input: &[u8]) -> Result<Vec<u8>, Lz4Error> {
    let Some((prefix, block)) = input.split_first_chunk::<4>() else {
        return Err(Lz4Error::MissingSizePrefix);
    };
    let expected = u32::from_le_bytes(*prefix) as usize;
    if let Some(output) = nanocode_sys::lz4::decompress_block(block, expected) {
        return Ok(output);
    }
    let mut output = alloc::vec![0; expected];
    let written = decompress_block(block, &mut output)?;
    if written != expected {
        return Err(Lz4Error::SizeMismatch {
            expected,
            actual: written,
        });
    }
    Ok(output)
}

fn decompress_block(block: &[u8], output: &mut [u8]) -> Result<usize, Lz4Error> {
    let mut pos = 0;
    let mut written = 0;
    loop {
        let token = *block.get(pos).ok_or(Lz4Error::ExpectedAnotherByte)?;
        pos += 1;
        let lit_len = read_length(block, &mut pos, usize::from(token >> 4))?;
        let literals = block
            .get(pos..pos.saturating_add(lit_len))
            .ok_or(Lz4Error::LiteralOutOfBounds)?;
        if lit_len > output.len() - written {
            return Err(Lz4Error::OutputOverflow);
        }
        output[written..written + lit_len].copy_from_slice(literals);
        written += lit_len;
        pos += lit_len;
        if pos == block.len() {
            return Ok(written);
        }
        let offset_slice = block
            .get(pos..pos + 2)
            .ok_or(Lz4Error::ExpectedAnotherByte)?;
        let offset = usize::from(u16::from_le_bytes([offset_slice[0], offset_slice[1]]));
        pos += 2;
        if offset == 0 {
            return Err(Lz4Error::OffsetZero);
        }
        if offset > written {
            return Err(Lz4Error::OffsetOutOfBounds);
        }
        let match_len = read_length(block, &mut pos, usize::from(token & 0xF))? + MIN_MATCH;
        if match_len > output.len() - written {
            return Err(Lz4Error::OutputOverflow);
        }
        let source = written - offset;
        let mut copied = 0;
        while copied < match_len {
            let step = (match_len - copied).min(offset + copied);
            output.copy_within(source..source + step, written + copied);
            copied += step;
        }
        written += match_len;
    }
}

fn read_length(block: &[u8], pos: &mut usize, nibble: usize) -> Result<usize, Lz4Error> {
    let mut length = nibble;
    if nibble != 15 {
        return Ok(length);
    }
    loop {
        let byte = *block.get(*pos).ok_or(Lz4Error::ExpectedAnotherByte)?;
        *pos += 1;
        length = length
            .checked_add(usize::from(byte))
            .ok_or(Lz4Error::OutputOverflow)?;
        if byte != 255 {
            return Ok(length);
        }
    }
}
