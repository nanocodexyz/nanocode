use crate::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BitDStreamStatus {
    Unfinished,
    EndOfBuffer,
    Completed,
    Overflow,
}

const CONTAINER_BYTES: usize = core::mem::size_of::<u64>();
const CONTAINER_BITS: u32 = u64::BITS;

#[inline(always)]
pub(crate) const fn highbit32(value: u32) -> u32 {
    debug_assert!(value != 0);
    31 - value.leading_zeros()
}

#[inline(always)]
fn read_u64_le(input: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(*input[offset..].first_chunk::<8>().unwrap())
}

#[derive(Debug, Clone)]
pub(crate) struct BitDStream<'a> {
    bit_container: u64,
    bits_consumed: u32,
    src: &'a [u8],
    pos: usize,
}

impl<'a> BitDStream<'a> {
    #[inline(always)]
    pub(crate) fn new(src: &'a [u8]) -> Result<Self> {
        let &last_byte = src.last().ok_or(Error::SrcSizeWrong)?;
        if last_byte == 0 {
            return Err(Error::Corruption("bitstream end marker is zero"));
        }
        let bits_consumed = 8 - highbit32(u32::from(last_byte));
        if src.len() >= CONTAINER_BYTES {
            let pos = src.len() - CONTAINER_BYTES;
            Ok(Self {
                bit_container: read_u64_le(src, pos),
                bits_consumed,
                src,
                pos,
            })
        } else {
            let mut bit_container = 0u64;
            for (i, &byte) in src.iter().enumerate() {
                bit_container |= u64::from(byte) << (i * 8);
            }
            Ok(Self {
                bit_container,
                bits_consumed: bits_consumed + ((CONTAINER_BYTES - src.len()) * 8) as u32,
                src,
                pos: 0,
            })
        }
    }

    #[inline(always)]
    pub(crate) const fn look_bits_fast(&self, nb_bits: u32) -> u64 {
        (self.bit_container << (self.bits_consumed & 63)) >> ((CONTAINER_BITS - nb_bits) & 63)
    }

    #[inline(always)]
    pub(crate) const fn skip_bits(&mut self, nb_bits: u32) {
        self.bits_consumed += nb_bits;
    }

    #[inline(always)]
    pub(crate) const fn read_bits(&mut self, nb_bits: u32) -> u64 {
        if nb_bits == 0 {
            return 0;
        }
        let value = if self.bits_consumed + nb_bits <= CONTAINER_BITS {
            self.look_bits_fast(nb_bits)
        } else {
            let start = CONTAINER_BITS
                .wrapping_sub(self.bits_consumed)
                .wrapping_sub(nb_bits);
            (self.bit_container >> (start & 63)) & ((1u64 << nb_bits) - 1)
        };
        self.bits_consumed += nb_bits;
        value
    }

    #[inline(always)]
    pub(crate) fn reload(&mut self) -> BitDStreamStatus {
        if self.bits_consumed > CONTAINER_BITS {
            return BitDStreamStatus::Overflow;
        }
        if self.pos >= CONTAINER_BYTES {
            self.pos -= (self.bits_consumed >> 3) as usize;
            self.bits_consumed &= 7;
            self.bit_container = read_u64_le(self.src, self.pos);
            return BitDStreamStatus::Unfinished;
        }
        if self.pos == 0 {
            return if self.bits_consumed < CONTAINER_BITS {
                BitDStreamStatus::EndOfBuffer
            } else {
                BitDStreamStatus::Completed
            };
        }
        let wanted = (self.bits_consumed >> 3) as usize;
        let nb_bytes = wanted.min(self.pos);
        let status = if wanted > self.pos {
            BitDStreamStatus::EndOfBuffer
        } else {
            BitDStreamStatus::Unfinished
        };
        self.pos -= nb_bytes;
        self.bits_consumed -= (nb_bytes * 8) as u32;
        self.bit_container = read_u64_le(self.src, self.pos);
        status
    }

    #[inline(always)]
    pub(crate) const fn end_of_stream(&self) -> bool {
        self.pos == 0 && self.bits_consumed == CONTAINER_BITS
    }
}
