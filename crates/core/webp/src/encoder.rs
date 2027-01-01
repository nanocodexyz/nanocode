use alloc::collections::BinaryHeap;
use alloc::vec::Vec;
use core::cmp::Reverse;

use crate::container::{
    FOURCC_EXIF, FOURCC_EXTENDED, FOURCC_ICC_PROFILE, FOURCC_LOSSLESS, FOURCC_RIFF, FOURCC_WEBP,
    LOSSLESS_SIGNATURE,
};
use crate::error::WebpError;
use crate::lossless::CODE_LENGTH_ORDER;

struct BitWriter {
    bytes: Vec<u8>,
    buf: u64,
    bits: u8,
}

impl BitWriter {
    fn write(&mut self, val: u64, count: u8) {
        self.buf |= val << self.bits;
        self.bits += count;
        if self.bits >= 64 {
            self.bytes.extend_from_slice(&self.buf.to_le_bytes());
            self.bits -= 64;
            self.buf = val.checked_shr(u32::from(count - self.bits)).unwrap_or(0);
        }
    }

    fn write_single(&mut self, sym: u8) {
        if sym <= 1 {
            self.write(1 | (u64::from(sym) << 3), 4);
        } else {
            self.write(5 | (u64::from(sym) << 3), 11);
        }
    }
}

fn build_huffman(freqs: &[u32], lens: &mut [u8], codes: &mut [u16], limit: u8) -> bool {
    if freqs.iter().filter(|&&f| f > 0).count() <= 1 {
        lens.fill(0);
        codes.fill(0);
        return false;
    }
    let n = freqs.len();
    let mut internal = Vec::new();
    let mut heap: BinaryHeap<Reverse<(u32, u16)>> = freqs
        .iter()
        .enumerate()
        .filter(|&(_, &f)| f > 0)
        .map(|(i, &f)| Reverse((f, i as u16)))
        .collect();
    while heap.len() > 1 {
        let Reverse((f1, i1)) = heap.pop().unwrap();
        let mut top = heap.peek_mut().unwrap();
        internal.push((i1, top.0.1));
        *top = Reverse((f1 + top.0.0, (internal.len() + n - 1) as u16));
    }
    lens.fill(0);
    let mut stack = alloc::vec![(heap.pop().unwrap().0.1, 0u8)];
    while let Some((node, d)) = stack.pop() {
        let node = usize::from(node);
        if node < n {
            lens[node] = d;
        } else {
            let (l, r) = internal[node - n];
            stack.extend([(l, d + 1), (r, d + 1)]);
        }
    }
    if lens.iter().copied().max().unwrap_or(0) > limit {
        let lim = usize::from(limit);
        let mut counts = [0u32; 16];
        for &l in lens.iter() {
            counts[usize::from(l.min(limit))] += 1;
        }
        let mut total: u32 = counts[1..=lim]
            .iter()
            .enumerate()
            .map(|(i, &c)| c << (lim - 1 - i))
            .sum();
        while total > 1u32 << limit {
            let mut l = lim - 1;
            while counts[l] == 0 {
                l -= 1;
            }
            counts[l] -= 1;
            counts[lim] -= 1;
            counts[l + 1] += 2;
            total -= 1;
        }
        let mut order: Vec<_> = freqs
            .iter()
            .copied()
            .enumerate()
            .filter(|&(_, f)| f > 0)
            .collect();
        order.sort_unstable_by_key(|&(_, f)| f);
        let mut l = limit;
        for (i, _) in order {
            while counts[usize::from(l)] == 0 {
                l -= 1;
            }
            lens[i] = l;
            counts[usize::from(l)] -= 1;
        }
    }
    codes.fill(0);
    let mut code = 0u32;
    for len in 1..=limit {
        for (i, &sl) in lens.iter().enumerate() {
            if sl == len {
                codes[i] = (code as u16).reverse_bits() >> (16 - len);
                code += 1;
            }
        }
        code <<= 1;
    }
    true
}

fn write_tree(w: &mut BitWriter, freqs: &[u32], lens: &mut [u8], codes: &mut [u16]) {
    if !build_huffman(freqs, lens, codes, 15) {
        w.write_single(freqs.iter().position(|&f| f > 0).unwrap_or(0) as u8);
        return;
    }
    let (mut cl_l, mut cl_c, mut cl_f) = ([0u8; 16], [0u16; 16], [0u32; 16]);
    for &l in lens.iter() {
        cl_f[usize::from(l)] += 1;
    }
    let single = !build_huffman(&cl_f, &mut cl_l, &mut cl_c, 7);
    w.write(15 << 1, 5);
    for pos in CODE_LENGTH_ORDER {
        let v = if pos >= 16 || cl_f[pos] == 0 {
            0
        } else if single {
            1
        } else {
            u64::from(cl_l[pos])
        };
        w.write(v, 3);
    }
    if lens.len() == 256 {
        w.write(1 | (3 << 1) | (254 << 4), 12);
    } else {
        w.write(0, 1);
    }
    if !single {
        for &l in lens.iter() {
            w.write(u64::from(cl_c[usize::from(l)]), cl_l[usize::from(l)]);
        }
    }
}

fn run_length(pixels: &[u8], pos: usize) -> usize {
    let px = &pixels[pos..pos + 4];
    let (mut len, mut next) = (0, pos + 4);
    while len < 4096 && pixels.get(next..next + 4) == Some(px) {
        len += 1;
        next += 4;
    }
    len
}

const fn run_symbol(len: usize) -> (usize, u8) {
    if len <= 4 {
        return (255 + len, 0);
    }
    let v = (len - 1) as u16;
    let hi = v.ilog2() as u16;
    (
        256 + (2 * hi + ((v >> (hi - 1)) & 1)) as usize,
        (hi - 1) as u8,
    )
}

fn encode_frame(pixels: &[u8], width: u32, height: u32, alpha: bool) -> Vec<u8> {
    let mut w = BitWriter {
        bytes: Vec::new(),
        buf: 0,
        bits: 0,
    };
    w.write(u64::from(LOSSLESS_SIGNATURE), 8);
    w.write(u64::from(width) - 1, 14);
    w.write(u64::from(height) - 1, 14);
    w.write(u64::from(alpha), 4);
    w.write(0b101 | (0b111001 << 3), 10);
    w.write_single(2);
    for _ in 0..4 {
        w.write_single(0);
    }
    w.write(0, 3);
    let mut res: Vec<u8> = if alpha {
        pixels.to_vec()
    } else {
        pixels
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect()
    };
    for px in res.as_chunks_mut::<4>().0 {
        px[0] = px[0].wrapping_sub(px[1]);
        px[2] = px[2].wrapping_sub(px[1]);
    }
    let rb = width as usize * 4;
    for y in (1..height as usize).rev() {
        let (prev, cur) = res[(y - 1) * rb..][..rb * 2].split_at_mut(rb);
        for (v, &above) in cur.iter_mut().zip(prev.iter()) {
            *v = v.wrapping_sub(above);
        }
    }
    for i in (4..rb).rev() {
        res[i] = res[i].wrapping_sub(res[i - 4]);
    }
    res[3] = res[3].wrapping_sub(255);
    let mut freqs = [[0u32; 280]; 4];
    let mut pos = 0;
    while pos < res.len() {
        for c in 0..if alpha { 4 } else { 3 } {
            freqs[c][usize::from(res[pos + c])] += 1;
        }
        let run = run_length(&res, pos);
        if run > 0 {
            freqs[1][run_symbol(run).0] += 1;
        }
        pos += (1 + run) * 4;
    }
    let (mut lens, mut codes) = ([[0u8; 280]; 4], [[0u16; 280]; 4]);
    for ch in [1, 0, 2, 3] {
        if ch == 3 && !alpha {
            w.write_single(0);
            continue;
        }
        let n = if ch == 1 { 280 } else { 256 };
        write_tree(
            &mut w,
            &freqs[ch][..n],
            &mut lens[ch][..n],
            &mut codes[ch][..n],
        );
    }
    w.write_single(1);
    pos = 0;
    while pos < res.len() {
        let px = &res[pos..pos + 4];
        let (r, g, b, a) = (
            usize::from(px[0]),
            usize::from(px[1]),
            usize::from(px[2]),
            usize::from(px[3]),
        );
        let (lg, lr, lb) = (lens[1][g], lens[0][r], lens[2][b]);
        let mut bits = u64::from(codes[1][g])
            | (u64::from(codes[0][r]) << lg)
            | (u64::from(codes[2][b]) << (lg + lr));
        let mut count = lg + lr + lb;
        if alpha {
            bits |= u64::from(codes[3][a]) << count;
            count += lens[3][a];
        }
        w.write(bits, count);
        let run = run_length(&res, pos);
        if run > 0 {
            let (sym, extra) = run_symbol(run);
            w.write(u64::from(codes[1][sym]), lens[1][sym]);
            if run > 4 {
                w.write((run as u64 - 1) & ((1 << extra) - 1), extra);
            }
        }
        pos += (1 + run) * 4;
    }
    if w.bits > 0 {
        w.bytes
            .extend_from_slice(&w.buf.to_le_bytes()[..usize::from(w.bits.div_ceil(8))]);
    }
    w.bytes
}

const fn chunk_size(len: usize) -> u32 {
    (len + len % 2) as u32 + 8
}

fn write_chunk(out: &mut Vec<u8>, fourcc: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&fourcc);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    if data.len() % 2 == 1 {
        out.push(0);
    }
}

pub fn encode(
    pixels: &[u8],
    width: u32,
    height: u32,
    alpha: bool,
    icc_profile: Option<&[u8]>,
    exif: Option<&[u8]>,
) -> Result<Vec<u8>, WebpError> {
    let expected = (u64::from(width) * u64::from(height)).saturating_mul(if alpha { 4 } else { 3 });
    if expected != pixels.len() as u64 {
        return Err(WebpError::PixelLength {
            expected,
            actual: pixels.len() as u64,
        });
    }
    if width == 0 || width > 16384 || height == 0 || height > 16384 {
        return Err(WebpError::Dimensions { width, height });
    }
    let frame = encode_frame(pixels, width, height, alpha);
    let (icc, exif) = (icc_profile.unwrap_or_default(), exif.unwrap_or_default());
    let extended = !icc.is_empty() || !exif.is_empty();
    let total = chunk_size(frame.len())
        + if extended {
            22 + if icc.is_empty() {
                0
            } else {
                chunk_size(icc.len())
            } + if exif.is_empty() {
                0
            } else {
                chunk_size(exif.len())
            }
        } else {
            4
        };
    let mut out = Vec::with_capacity(total as usize + 8);
    out.extend_from_slice(&FOURCC_RIFF);
    out.extend_from_slice(&total.to_le_bytes());
    out.extend_from_slice(&FOURCC_WEBP);
    if extended {
        let mut vp8x = [0u8; 10];
        vp8x[0] = (u8::from(!icc.is_empty()) << 5)
            | (u8::from(alpha) << 4)
            | (u8::from(!exif.is_empty()) << 3);
        vp8x[4..7].copy_from_slice(&(width - 1).to_le_bytes()[..3]);
        vp8x[7..10].copy_from_slice(&(height - 1).to_le_bytes()[..3]);
        write_chunk(&mut out, FOURCC_EXTENDED, &vp8x);
        if !icc.is_empty() {
            write_chunk(&mut out, FOURCC_ICC_PROFILE, icc);
        }
    }
    write_chunk(&mut out, FOURCC_LOSSLESS, &frame);
    if !exif.is_empty() {
        write_chunk(&mut out, FOURCC_EXIF, exif);
    }
    Ok(out)
}
