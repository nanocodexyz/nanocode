use alloc::vec;
use alloc::vec::Vec;

use crate::container::LOSSLESS_SIGNATURE;
use crate::error::WebpError;
use crate::huffman::HuffmanTree;
use crate::lossless_transform::{Transform, subsample};

pub(crate) const CODE_LENGTH_ORDER: [usize; 19] = [
    17, 18, 0, 1, 2, 3, 4, 5, 16, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
];
const DISTANCE_MAP: [u8; 120] = [
    0x17, 0x08, 0x18, 0x16, 0x27, 0x09, 0x28, 0x26, 0x19, 0x15, 0x29, 0x25, 0x37, 0x0a, 0x38, 0x36,
    0x1a, 0x14, 0x39, 0x35, 0x2a, 0x24, 0x47, 0x0b, 0x48, 0x46, 0x1b, 0x13, 0x3a, 0x34, 0x49, 0x45,
    0x2b, 0x23, 0x57, 0x4a, 0x44, 0x3b, 0x33, 0x0c, 0x58, 0x56, 0x1c, 0x12, 0x59, 0x55, 0x2c, 0x22,
    0x4b, 0x43, 0x5a, 0x54, 0x3c, 0x32, 0x67, 0x0d, 0x68, 0x66, 0x1d, 0x11, 0x69, 0x65, 0x2d, 0x21,
    0x5b, 0x53, 0x4c, 0x42, 0x6a, 0x64, 0x3d, 0x31, 0x77, 0x0e, 0x78, 0x76, 0x5c, 0x52, 0x1e, 0x10,
    0x6b, 0x63, 0x4d, 0x41, 0x79, 0x75, 0x2e, 0x20, 0x7a, 0x74, 0x3e, 0x30, 0x6c, 0x62, 0x5d, 0x51,
    0x0f, 0x7b, 0x73, 0x4e, 0x40, 0x1f, 0x2f, 0x6d, 0x61, 0x3f, 0x7c, 0x72, 0x5e, 0x50, 0x4f, 0x7d,
    0x71, 0x6e, 0x60, 0x5f, 0x7e, 0x70, 0x6f, 0x7f,
];
const ALPHABETS: [u16; 5] = [280, 256, 256, 256, 40];

pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    bits: u8,
}

impl<'a> BitReader<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            buf: 0,
            bits: 0,
        }
    }

    #[inline(always)]
    fn fill(&mut self) {
        let rem = &self.data[self.pos..];
        if let Some(bytes) = rem.first_chunk::<8>() {
            self.pos += usize::from((63 - self.bits) / 8);
            self.buf |= u64::from_le_bytes(*bytes) << self.bits;
            self.bits |= 56;
            return;
        }
        for &byte in rem {
            if self.bits >= 56 {
                break;
            }
            self.buf |= u64::from(byte) << self.bits;
            self.bits += 8;
            self.pos += 1;
        }
    }

    #[inline(always)]
    pub(crate) const fn peek_full(&self) -> u64 {
        self.buf
    }

    #[inline(always)]
    pub(crate) const fn consume(&mut self, bits: u8) -> Result<(), WebpError> {
        if self.bits < bits {
            return Err(WebpError::Bitstream);
        }
        self.buf >>= bits;
        self.bits -= bits;
        Ok(())
    }

    fn read_bits(&mut self, bits: u8) -> Result<u32, WebpError> {
        if self.bits < bits {
            self.fill();
        }
        let val = (self.buf & ((1 << bits) - 1)) as u32;
        self.consume(bits)?;
        Ok(val)
    }
}

struct ColorCache {
    bits: u8,
    colors: Vec<[u8; 4]>,
}

impl ColorCache {
    #[inline(always)]
    fn insert(&mut self, c: [u8; 4]) {
        let p = (u32::from(c[3]) << 24)
            | (u32::from(c[0]) << 16)
            | (u32::from(c[1]) << 8)
            | u32::from(c[2]);
        self.colors[(0x1e35a7bd_u32.wrapping_mul(p) >> (32 - u32::from(self.bits))) as usize] = c;
    }
}

struct LosslessDecoder<'a> {
    r: BitReader<'a>,
    transforms: [Option<Transform>; 4],
    order: [u8; 4],
    count: usize,
    width: u16,
    height: u16,
}

pub(crate) fn decode_explicit(
    stream: &[u8],
    width: u32,
    height: u32,
    out: &mut [u8],
) -> Result<(), WebpError> {
    let mut dec = LosslessDecoder::new(stream, 0, 0);
    let sig = dec.r.read_bits(8)? as u8;
    if sig != LOSSLESS_SIGNATURE {
        return Err(WebpError::LosslessSignature(sig));
    }
    dec.width = dec.r.read_bits(14)? as u16 + 1;
    dec.height = dec.r.read_bits(14)? as u16 + 1;
    if u32::from(dec.width) != width || u32::from(dec.height) != height {
        return Err(WebpError::ImageSizes);
    }
    let _ = dec.r.read_bits(1)?;
    let ver = dec.r.read_bits(3)? as u8;
    if ver != 0 {
        return Err(WebpError::LosslessVersion(ver));
    }
    dec.decode(out)
}

pub(crate) fn decode_implicit(
    stream: &[u8],
    width: u16,
    height: u16,
    out: &mut [u8],
) -> Result<(), WebpError> {
    LosslessDecoder::new(stream, width, height).decode(out)
}

impl<'a> LosslessDecoder<'a> {
    const fn new(stream: &'a [u8], width: u16, height: u16) -> Self {
        Self {
            r: BitReader::new(stream),
            transforms: [None, None, None, None],
            order: [0; 4],
            count: 0,
            width,
            height,
        }
    }

    fn decode(&mut self, out: &mut [u8]) -> Result<(), WebpError> {
        let mut w = self.width;
        while self.r.read_bits(1)? == 1 {
            let kind = self.r.read_bits(2)? as u8;
            if self.transforms[usize::from(kind)].is_some() {
                return Err(WebpError::Transform);
            }
            self.order[self.count] = kind;
            self.count += 1;
            let t = match kind {
                0 | 1 => {
                    let size_bits = self.r.read_bits(3)? as u8 + 2;
                    let (bw, bh) = (
                        subsample(usize::from(w), size_bits) as u16,
                        subsample(usize::from(self.height), size_bits) as u16,
                    );
                    let mut data = vec![0; usize::from(bw) * usize::from(bh) * 4];
                    self.decode_stream(bw, bh, false, &mut data)?;
                    if kind == 0 {
                        Transform::Predictor { size_bits, data }
                    } else {
                        Transform::Color { size_bits, data }
                    }
                }
                2 => Transform::SubtractGreen,
                _ => {
                    let table_size = self.r.read_bits(8)? as u16 + 1;
                    let mut table = vec![0; usize::from(table_size) * 4];
                    self.decode_stream(table_size, 1, false, &mut table)?;
                    let bits = match table_size {
                        0..=2 => 3,
                        3..=4 => 2,
                        5..=16 => 1,
                        _ => 0,
                    };
                    w = subsample(usize::from(w), bits) as u16;
                    for i in 4..table.len() {
                        table[i] = table[i].wrapping_add(table[i - 4]);
                    }
                    Transform::ColorIndexing { table_size, table }
                }
            };
            self.transforms[usize::from(kind)] = Some(t);
        }
        let bytes = usize::from(w) * usize::from(self.height) * 4;
        self.decode_stream(w, self.height, true, &mut out[..bytes])?;
        for &kind in self.order[..self.count].iter().rev() {
            if let Some(t) = self.transforms[usize::from(kind)].as_ref() {
                t.apply(out, &mut w, self.width, self.height);
            }
        }
        Ok(())
    }

    fn decode_stream(
        &mut self,
        width: u16,
        height: u16,
        is_argb: bool,
        data: &mut [u8],
    ) -> Result<(), WebpError> {
        let mut cache = if self.r.read_bits(1)? == 1 {
            let bits = self.r.read_bits(4)? as u8;
            if !(1..=11).contains(&bits) {
                return Err(WebpError::ColorCacheBits(bits));
            }
            Some(ColorCache {
                bits,
                colors: vec![[0; 4]; 1 << bits],
            })
        } else {
            None
        };
        let (mut group_count, mut bits, mut ew, mut image) = (1u32, 0u8, 1u16, Vec::new());
        if is_argb && self.r.read_bits(1)? == 1 {
            bits = self.r.read_bits(3)? as u8 + 2;
            ew = subsample(usize::from(width), bits) as u16;
            let eh = subsample(usize::from(height), bits) as u16;
            let mut meta = vec![0; usize::from(ew) * usize::from(eh) * 4];
            self.decode_stream(ew, eh, false, &mut meta)?;
            image = meta
                .as_chunks::<4>()
                .0
                .iter()
                .map(|px| {
                    let code = (u16::from(px[0]) << 8) | u16::from(px[1]);
                    group_count = group_count.max(u32::from(code) + 1);
                    code
                })
                .collect();
        }
        let mut groups = Vec::with_capacity(group_count as usize);
        for _ in 0..group_count {
            let mut g: [HuffmanTree; 5] = Default::default();
            for (i, tree) in g.iter_mut().enumerate() {
                let extra = if i == 0 {
                    cache.as_ref().map_or(0, |c| 1 << c.bits)
                } else {
                    0
                };
                *tree = self.read_huffman_code(ALPHABETS[i] + extra)?;
            }
            groups.push(g);
        }
        let mask = if bits == 0 { u16::MAX } else { (1 << bits) - 1 };
        let (w, total) = (usize::from(width), usize::from(width) * usize::from(height));
        let group_at = |x: usize, y: usize| -> usize {
            if bits == 0 {
                0
            } else {
                usize::from(image[(y >> bits) * usize::from(ew) + (x >> bits)])
            }
        };
        let mut trees = &groups[group_at(0, 0)];
        let (mut idx, mut block_end) = (0usize, 0usize);
        while idx < total {
            self.r.fill();
            if idx >= block_end {
                let (x, y) = (idx % w, idx / w);
                block_end = (x | usize::from(mask)).min(w - 1) + y * w + 1;
                trees = &groups[group_at(x, y)];
                let count = if bits == 0 { total } else { block_end - idx };
                if trees[..4].iter().all(HuffmanTree::is_single) {
                    let g = trees[0].read_symbol(&mut self.r)?;
                    if g < 256 {
                        let color = [
                            trees[1].read_symbol(&mut self.r)? as u8,
                            g as u8,
                            trees[2].read_symbol(&mut self.r)? as u8,
                            trees[3].read_symbol(&mut self.r)? as u8,
                        ];
                        data[idx * 4..(idx + count) * 4]
                            .as_chunks_mut::<4>()
                            .0
                            .fill(color);
                        if let Some(c) = cache.as_mut() {
                            c.insert(color);
                        }
                        idx += count;
                        continue;
                    }
                }
            }
            let code = trees[0].read_symbol(&mut self.r)?;
            if code < 256 {
                let r = trees[1].read_symbol(&mut self.r)? as u8;
                let b = trees[2].read_symbol(&mut self.r)? as u8;
                if self.r.bits < 15 {
                    self.r.fill();
                }
                let a = trees[3].read_symbol(&mut self.r)? as u8;
                let color = [r, code as u8, b, a];
                data[idx * 4..][..4].copy_from_slice(&color);
                if let Some(c) = cache.as_mut() {
                    c.insert(color);
                }
                idx += 1;
            } else if code < 280 {
                let len = copy_dist(&mut self.r, code - 256)?;
                let ds = trees[4].read_symbol(&mut self.r)?;
                let dc = copy_dist(&mut self.r, ds)?;
                let dist = if dc > 120 {
                    dc - 120
                } else {
                    let p = DISTANCE_MAP[dc - 1];
                    (i64::from((p & 0xf) as i8 - 7) + i64::from(p >> 4) * w as i64).max(1) as usize
                };
                if idx < dist || total - idx < len {
                    return Err(WebpError::Bitstream);
                }
                let (s, tot, step) = (idx * 4, len * 4, dist * 4);
                let src = s - step;
                if dist == 1 {
                    let color: [u8; 4] = data[src..s].try_into().unwrap();
                    data[s..s + tot].as_chunks_mut::<4>().0.fill(color);
                } else {
                    let mut off = 0;
                    while off < tot {
                        let n = step.min(tot - off);
                        data.copy_within(src + off..src + off + n, s + off);
                        off += n;
                    }
                    if let Some(c) = cache.as_mut() {
                        for &px in data[s..s + tot].as_chunks::<4>().0 {
                            c.insert(px);
                        }
                    }
                }
                idx += len;
            } else {
                let c = cache.as_ref().ok_or(WebpError::Bitstream)?;
                data[idx * 4..][..4].copy_from_slice(&c.colors[usize::from(code - 280)]);
                idx += 1;
            }
        }
        Ok(())
    }

    fn read_huffman_code(&mut self, alphabet: u16) -> Result<HuffmanTree, WebpError> {
        if self.r.read_bits(1)? == 1 {
            let count = self.r.read_bits(1)? + 1;
            let wide = self.r.read_bits(1)? as u8;
            let zero = self.r.read_bits(1 + 7 * wide)? as u16;
            if zero >= alphabet {
                return Err(WebpError::Bitstream);
            }
            if count == 1 {
                return Ok(HuffmanTree::Single(zero));
            }
            let one = self.r.read_bits(8)? as u16;
            if one >= alphabet {
                return Err(WebpError::Bitstream);
            }
            return Ok(HuffmanTree::two_symbols(zero, one));
        }
        let mut cl = [0u16; 19];
        let count = 4 + self.r.read_bits(4)? as usize;
        for &pos in &CODE_LENGTH_ORDER[..count] {
            cl[pos] = self.r.read_bits(3)? as u16;
        }
        let table = HuffmanTree::from_lengths(&cl)?;
        let mut left = if self.r.read_bits(1)? == 1 {
            let bits = 2 + 2 * self.r.read_bits(3)? as u8;
            let m = self.r.read_bits(bits)? as u16;
            if m > alphabet - 2 {
                return Err(WebpError::Bitstream);
            }
            2 + m
        } else {
            alphabet
        };
        let mut lengths = vec![0u16; usize::from(alphabet)];
        let (mut prev, mut sym) = (8u16, 0u16);
        while sym < alphabet && left > 0 {
            left -= 1;
            self.r.fill();
            let code = table.read_symbol(&mut self.r)?;
            if code < 16 {
                lengths[usize::from(sym)] = code;
                sym += 1;
                if code != 0 {
                    prev = code;
                }
                continue;
            }
            let (extra, off) = match code {
                16 => (2, 3),
                17 => (3, 3),
                18 => (7, 11),
                _ => return Err(WebpError::Bitstream),
            };
            let rep = self.r.read_bits(extra)? as u16 + off;
            if sym + rep > alphabet {
                return Err(WebpError::Bitstream);
            }
            lengths[usize::from(sym)..usize::from(sym + rep)].fill(if code == 16 {
                prev
            } else {
                0
            });
            sym += rep;
        }
        HuffmanTree::from_lengths(&lengths)
    }
}

fn copy_dist(r: &mut BitReader<'_>, prefix: u16) -> Result<usize, WebpError> {
    if prefix < 4 {
        return Ok(usize::from(prefix + 1));
    }
    let extra = ((prefix - 2) >> 1) as u8;
    let bits = (r.buf & ((1 << extra) - 1)) as usize;
    r.consume(extra)?;
    Ok(((2 + (usize::from(prefix) & 1)) << extra) + bits + 1)
}
