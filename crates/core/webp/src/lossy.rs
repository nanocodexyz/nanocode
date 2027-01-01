use alloc::vec;
use alloc::vec::Vec;

use crate::boolean::{BooleanDecoder, tree};
use crate::container::{LOSSY_DIMENSION_MASK, LOSSY_MAGIC};
use crate::error::WebpError;
use crate::loop_filter;
use crate::lossy_tables::{
    AC_QUANTIZERS, DC_QUANTIZERS, INTRA_MODE_PROBABILITIES, TOKEN_PROBABILITIES,
    TOKEN_UPDATE_PROBABILITIES, TokenProbabilities,
};
use crate::stream::Cursor;

const SEGMENT_TREE: [[u8; 2]; 3] = tree([2, 4, -0, -1, -2, -3]);
const LUMA_TREE: [[u8; 2]; 4] = tree([-4, 2, 4, 6, -0, -1, -2, -3]);
const LUMA_PROBS: [u8; 4] = [145, 156, 163, 128];
const INTRA_TREE: [[u8; 2]; 9] = tree([
    -0, 2, -1, 4, -2, 6, 8, 12, -3, 10, -5, -6, -4, 14, -7, 16, -8, -9,
]);
const CHROMA_TREE: [[u8; 2]; 3] = tree([-0, 2, -1, 4, -2, -3]);
const CHROMA_PROBS: [u8; 3] = [142, 114, 183];
const TOKEN_TREE: [[u8; 2]; 11] = tree([
    -11, 2, -0, 4, -1, 6, 8, 12, -2, 10, -3, -4, 14, 16, -5, -6, 18, 20, -7, -8, -9, -10,
]);
const CAT_PROBS: [&[u8]; 6] = [
    &[159],
    &[165, 145],
    &[173, 148, 140],
    &[176, 155, 140, 135],
    &[180, 157, 141, 134, 130],
    &[254, 254, 243, 230, 196, 177, 153, 140, 133, 130, 129],
];
const CAT_BASE: [i32; 6] = [5, 7, 11, 19, 35, 67];
const BANDS: [u8; 16] = [0, 1, 2, 3, 6, 4, 5, 6, 6, 6, 6, 6, 6, 6, 6, 7];
const ZIGZAG: [u8; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];
const LUMA_TO_INTRA: [u8; 4] = [0, 2, 3, 1];

#[derive(Clone, Copy, Default)]
struct MacroBlock {
    intra: [u8; 16],
    complexity: [u8; 9],
    luma_mode: u8,
    chroma_mode: u8,
    segment: u8,
    skipped: bool,
    nonzero: bool,
}

#[derive(Clone, Copy, Default)]
struct Segment {
    quant: [[i16; 2]; 3],
    delta: bool,
    q_level: i8,
    f_level: i8,
}

pub(crate) struct Frame {
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) luma: Vec<u8>,
    pub(crate) chroma_blue: Vec<u8>,
    pub(crate) chroma_red: Vec<u8>,
}

impl Frame {
    pub(crate) fn buffer_width(&self) -> usize {
        usize::from(self.width).div_ceil(16) * 16
    }
}

pub(crate) enum Expected {
    Size { width: u32, height: u32 },
    AreaAtMost(u64),
}

struct LossyDecoder<'a> {
    stream: Cursor<'a>,
    hdr: BooleanDecoder<'a>,
    parts: [BooleanDecoder<'a>; 8],
    part_count: usize,
    width: u16,
    height: u16,
    mb_w: usize,
    mb_h: usize,
    seg_enabled: bool,
    seg_update_map: bool,
    segments: [Segment; 4],
    seg_probs: [u8; 3],
    simple_filter: bool,
    filter_level: u8,
    sharpness: u8,
    filter_adj: bool,
    ref_delta: [i32; 4],
    mode_delta: [i32; 4],
    token_probs: TokenProbabilities,
    skip_prob: Option<u8>,
    top: Vec<MacroBlock>,
    left: MacroBlock,
}

pub(crate) fn decode(stream: &[u8], expected: Expected) -> Result<Frame, WebpError> {
    let mut dec = LossyDecoder {
        stream: Cursor::new(stream),
        hdr: BooleanDecoder::new(&[]),
        parts: core::array::from_fn(|_| BooleanDecoder::new(&[])),
        part_count: 1,
        width: 0,
        height: 0,
        mb_w: 0,
        mb_h: 0,
        seg_enabled: false,
        seg_update_map: false,
        segments: [Segment::default(); 4],
        seg_probs: [255; 3],
        simple_filter: false,
        filter_level: 0,
        sharpness: 0,
        filter_adj: false,
        ref_delta: [0; 4],
        mode_delta: [0; 4],
        token_probs: TOKEN_PROBABILITIES,
        skip_prob: None,
        top: Vec::new(),
        left: MacroBlock::default(),
    };
    dec.read_frame_header()?;
    let (w, h) = (u64::from(dec.width), u64::from(dec.height));
    let err = match expected {
        Expected::Size { width, height } => {
            (w != u64::from(width) || h != u64::from(height)).then_some(WebpError::ImageSizes)
        }
        Expected::AreaAtMost(area) => (w * h > area).then_some(WebpError::FramePixels),
    };
    if let Some(err) = err {
        dec.decode_macroblocks(None)?;
        return Err(err);
    }
    let mut frame = Frame {
        width: dec.width,
        height: dec.height,
        luma: vec![0; dec.mb_w * dec.mb_h * 256],
        chroma_blue: vec![0; dec.mb_w * dec.mb_h * 64],
        chroma_red: vec![0; dec.mb_w * dec.mb_h * 64],
    };
    let mbs = dec.decode_macroblocks(Some(&mut frame))?;
    dec.filter(&mut frame, &mbs);
    Ok(frame)
}

impl<'a> LossyDecoder<'a> {
    fn read_frame_header(&mut self) -> Result<(), WebpError> {
        let tag = self.stream.read_u24()?;
        let keyframe = tag & 1 == 0;
        if keyframe {
            let magic = self.stream.read_array::<3>()?;
            if magic != LOSSY_MAGIC {
                return Err(WebpError::LossyMagic(magic));
            }
            self.width = self.stream.read_u16()? & LOSSY_DIMENSION_MASK;
            self.height = self.stream.read_u16()? & LOSSY_DIMENSION_MASK;
            (self.mb_w, self.mb_h) = (
                usize::from(self.width).div_ceil(16),
                usize::from(self.height).div_ceil(16),
            );
            self.top = vec![MacroBlock::default(); self.mb_w];
        }
        self.hdr = BooleanDecoder::new(self.stream.read((tag >> 5) as usize)?);
        if keyframe {
            let cs = self.hdr.read_literal(1);
            let _ = self.hdr.read_literal(1);
            if cs != 0 {
                return Err(WebpError::LossyColorSpace(cs));
            }
        }
        self.seg_enabled = self.hdr.read_flag();
        if self.seg_enabled {
            self.seg_update_map = self.hdr.read_flag();
            if self.hdr.read_flag() {
                let delta = !self.hdr.read_flag();
                for s in &mut self.segments {
                    s.delta = delta;
                }
                for s in &mut self.segments {
                    s.q_level = self.hdr.read_signed(7) as i8;
                }
                for s in &mut self.segments {
                    s.f_level = self.hdr.read_signed(6) as i8;
                }
            }
            if self.seg_update_map {
                for p in &mut self.seg_probs {
                    *p = if self.hdr.read_flag() {
                        self.hdr.read_literal(8)
                    } else {
                        255
                    };
                }
            }
            self.hdr.ensure()?;
        }
        self.simple_filter = self.hdr.read_flag();
        self.filter_level = self.hdr.read_literal(6);
        self.sharpness = self.hdr.read_literal(3);
        self.filter_adj = self.hdr.read_flag();
        if self.filter_adj && self.hdr.read_flag() {
            for d in self.ref_delta.iter_mut().chain(&mut self.mode_delta) {
                *d = self.hdr.read_signed(6);
            }
            self.hdr.ensure()?;
        }
        self.part_count = 1 << self.hdr.read_literal(2);
        self.hdr.ensure()?;
        if self.part_count > 1 {
            let sizes = self.stream.read(3 * (self.part_count - 1))?;
            for (i, s) in sizes.as_chunks::<3>().0.iter().enumerate() {
                let len = usize::from(s[0]) | (usize::from(s[1]) << 8) | (usize::from(s[2]) << 16);
                self.parts[i] = BooleanDecoder::new(self.stream.read(len)?);
            }
        }
        self.parts[self.part_count - 1] = BooleanDecoder::new(self.stream.remaining());
        let dc = |i: i32| DC_QUANTIZERS[i.clamp(0, 127) as usize];
        let ac = |i: i32| AC_QUANTIZERS[i.clamp(0, 127) as usize];
        let y_ac = self.hdr.read_literal(7);
        let d: [i32; 5] = core::array::from_fn(|_| self.hdr.read_signed(4));
        for s in &mut self.segments[..if self.seg_enabled { 4 } else { 1 }] {
            let base = i32::from(if !self.seg_enabled {
                i16::from(y_ac)
            } else if s.delta {
                i16::from(s.q_level) + i16::from(y_ac)
            } else {
                i16::from(s.q_level)
            });
            s.quant = [
                [dc(base + d[0]), ac(base)],
                [
                    dc(base + d[1]) * 2,
                    ((i32::from(ac(base + d[2])) * 155 / 100) as i16).max(8),
                ],
                [dc(base + d[3]).min(132), ac(base + d[4])],
            ];
        }
        self.hdr.ensure()?;
        if !keyframe {
            return Err(WebpError::NonKeyframe);
        }
        let _ = self.hdr.read_literal(1);
        for (prob, &upd) in self
            .token_probs
            .as_flattened_mut()
            .as_flattened_mut()
            .as_flattened_mut()
            .iter_mut()
            .zip(
                TOKEN_UPDATE_PROBABILITIES
                    .as_flattened()
                    .as_flattened()
                    .as_flattened(),
            )
        {
            if self.hdr.read_bit(upd) {
                *prob = self.hdr.read_literal(8);
            }
        }
        self.skip_prob = (self.hdr.read_literal(1) == 1).then(|| self.hdr.read_literal(8));
        self.hdr.ensure()
    }

    fn decode_macroblocks(
        &mut self,
        mut frame: Option<&mut Frame>,
    ) -> Result<Vec<MacroBlock>, WebpError> {
        let mut mbs = Vec::with_capacity(if frame.is_some() {
            self.mb_w * self.mb_h
        } else {
            0
        });
        let mut top_y = vec![127u8; usize::from(self.width) + 20];
        let (mut top_u, mut top_v) = (vec![127u8; 8 * self.mb_w], vec![127u8; 8 * self.mb_w]);
        for row in 0..self.mb_h {
            let part = row % self.part_count;
            self.left = MacroBlock::default();
            let (mut ly, mut lu, mut lv) = ([129u8; 17], [129u8; 9], [129u8; 9]);
            for col in 0..self.mb_w {
                let mut mb = self.read_mb_header(col)?;
                let coeffs = if mb.skipped {
                    let s = usize::from(mb.luma_mode == 4);
                    self.left.complexity[s..].fill(0);
                    self.top[col].complexity[s..].fill(0);
                    [0; 384]
                } else {
                    self.read_residuals(&mut mb, col, part)?
                };
                if let Some(frame) = frame.as_deref_mut() {
                    let bw = frame.buffer_width();
                    let mut y_ws = [0u8; 17 * 21];
                    predict_plane::<16, 21>(
                        &mut y_ws,
                        &mut frame.luma,
                        bw,
                        &mut top_y,
                        &mut ly,
                        (col, row),
                        mb.luma_mode,
                        0,
                        &mb.intra,
                        &coeffs,
                    );
                    let mut c_ws = [0u8; 81];
                    predict_plane::<8, 9>(
                        &mut c_ws,
                        &mut frame.chroma_blue,
                        bw / 2,
                        &mut top_u,
                        &mut lu,
                        (col, row),
                        mb.chroma_mode,
                        16,
                        &mb.intra,
                        &coeffs,
                    );
                    predict_plane::<8, 9>(
                        &mut c_ws,
                        &mut frame.chroma_red,
                        bw / 2,
                        &mut top_v,
                        &mut lv,
                        (col, row),
                        mb.chroma_mode,
                        20,
                        &mb.intra,
                        &coeffs,
                    );
                    mbs.push(mb);
                }
            }
        }
        Ok(mbs)
    }

    fn read_mb_header(&mut self, col: usize) -> Result<MacroBlock, WebpError> {
        let mut mb = MacroBlock::default();
        let dec = &mut self.hdr;
        if self.seg_enabled && self.seg_update_map {
            mb.segment = dec.read_tree(&SEGMENT_TREE, &self.seg_probs, 0);
        }
        mb.skipped = self.skip_prob.is_some_and(|p| dec.read_bit(p));
        mb.luma_mode = dec.read_tree(&LUMA_TREE, &LUMA_PROBS, 0);
        let top = &mut self.top[col];
        if mb.luma_mode == 4 {
            for y in 0..4 {
                for x in 0..4 {
                    let idx =
                        (usize::from(top.intra[12 + x]) * 10 + usize::from(self.left.intra[y])) * 9;
                    let mode =
                        dec.read_tree(&INTRA_TREE, &INTRA_MODE_PROBABILITIES[idx..idx + 9], 0);
                    mb.intra[x + y * 4] = mode;
                    top.intra[12 + x] = mode;
                    self.left.intra[y] = mode;
                }
            }
        } else {
            let mode = LUMA_TO_INTRA[usize::from(mb.luma_mode)];
            mb.intra[12..16].fill(mode);
            self.left.intra[..4].fill(mode);
        }
        mb.chroma_mode = dec.read_tree(&CHROMA_TREE, &CHROMA_PROBS, 0);
        (top.chroma_mode, top.luma_mode, top.intra) = (mb.chroma_mode, mb.luma_mode, mb.intra);
        dec.ensure()?;
        Ok(mb)
    }

    fn read_coeffs(
        &mut self,
        block: &mut [i32],
        part: usize,
        plane: usize,
        mut comp: usize,
        q: [i16; 2],
    ) -> Result<bool, WebpError> {
        let probs = &self.token_probs[plane];
        let dec = &mut self.parts[part];
        let (mut any, mut after_zero) = (false, false);
        for i in usize::from(plane == 0)..16 {
            let tok = dec.read_tree(
                &TOKEN_TREE,
                &probs[usize::from(BANDS[i])][comp],
                usize::from(after_zero),
            );
            let mut val = match tok {
                11 => break,
                0 => {
                    (after_zero, any, comp) = (true, true, 0);
                    continue;
                }
                5..=10 => {
                    let cat = usize::from(tok - 5);
                    CAT_BASE[cat]
                        + CAT_PROBS[cat]
                            .iter()
                            .fold(0i32, |a, &p| a + a + i32::from(dec.read_bit(p)))
                }
                lit => i32::from(lit),
            };
            after_zero = false;
            comp = match val {
                0 => 0,
                1 => 1,
                _ => 2,
            };
            if dec.read_flag() {
                val = -val;
            }
            let pos = usize::from(ZIGZAG[i]);
            block[pos] = val * i32::from(q[usize::from(pos > 0)]);
            any = true;
        }
        dec.ensure()?;
        Ok(any)
    }

    fn read_residuals(
        &mut self,
        mb: &mut MacroBlock,
        col: usize,
        part: usize,
    ) -> Result<[i32; 384], WebpError> {
        let q = self.segments[usize::from(mb.segment)].quant;
        let mut blocks = [0i32; 384];
        let plane = if mb.luma_mode == 4 {
            3
        } else {
            let comp = usize::from(self.top[col].complexity[0] + self.left.complexity[0]);
            let mut y2 = [0i32; 16];
            let nz = self.read_coeffs(&mut y2, part, 1, comp, q[1])?;
            self.left.complexity[0] = u8::from(nz);
            self.top[col].complexity[0] = u8::from(nz);
            transform_4x4(&mut y2, 3, |x0, x1, x2, x3, add, sh| {
                let (a, b, c, d) = (x0 + x3, x1 + x2, x1 - x2, x0 - x3);
                [
                    (a + b + add) >> sh,
                    (c + d + add) >> sh,
                    (a - b + add) >> sh,
                    (d - c + add) >> sh,
                ]
            });
            for (i, &v) in y2.iter().enumerate() {
                blocks[16 * i] = v;
            }
            0
        };
        for (pl, grid, ctx, first, q_pair) in [
            (plane, 4, 1, 0, q[0]),
            (2, 2, 5, 16, q[2]),
            (2, 2, 7, 20, q[2]),
        ] {
            for y in 0..grid {
                let mut left = self.left.complexity[y + ctx];
                for x in 0..grid {
                    let block = &mut blocks[(first + x + y * grid) * 16..][..16];
                    let comp = usize::from(self.top[col].complexity[x + ctx] + left);
                    let nz = self.read_coeffs(block, part, pl, comp, q_pair)?;
                    if block[0] != 0 || nz {
                        mb.nonzero = true;
                        transform_4x4(block, 4, |x0, x1, x2, x3, add, sh| {
                            let (x0, x1, x2, x3, add) = (
                                i64::from(x0),
                                i64::from(x1),
                                i64::from(x2),
                                i64::from(x3),
                                i64::from(add),
                            );
                            let (a, b) = (x0 + x2, x0 - x2);
                            let c = ((x1 * 35468) >> 16) - (x3 + ((x3 * 20091) >> 16));
                            let d = (x1 + ((x1 * 20091) >> 16)) + ((x3 * 35468) >> 16);
                            [
                                ((a + d + add) >> sh) as i32,
                                ((b + c + add) >> sh) as i32,
                                ((b - c + add) >> sh) as i32,
                                ((a - d + add) >> sh) as i32,
                            ]
                        });
                    }
                    left = u8::from(nz);
                    self.top[col].complexity[x + ctx] = left;
                }
                self.left.complexity[y + ctx] = left;
            }
        }
        Ok(blocks)
    }

    fn filter(&self, frame: &mut Frame, mbs: &[MacroBlock]) {
        for row in 0..self.mb_h {
            for col in 0..self.mb_w {
                let mb = &mbs[row * self.mb_w + col];
                let mut level = i32::from(self.filter_level);
                if level == 0 {
                    continue;
                }
                if self.seg_enabled {
                    let s = self.segments[usize::from(mb.segment)];
                    level = if s.delta {
                        level + i32::from(s.f_level)
                    } else {
                        i32::from(s.f_level)
                    };
                }
                level = level.clamp(0, 63);
                if self.filter_adj {
                    level += self.ref_delta[0]
                        + if mb.luma_mode == 4 {
                            self.mode_delta[0]
                        } else {
                            0
                        };
                }
                let level = level.clamp(0, 63) as u8;
                if level == 0 {
                    continue;
                }
                let mut interior = level;
                if self.sharpness > 0 {
                    interior = (interior >> if self.sharpness > 4 { 2 } else { 1 })
                        .min(9 - self.sharpness);
                }
                let hev = if level >= 40 {
                    2
                } else if level >= 15 {
                    1
                } else {
                    0
                };
                let inner = mb.luma_mode == 4 || (!mb.skipped && mb.nonzero);
                loop_filter::filter_macroblock(
                    frame,
                    self.mb_w,
                    row,
                    col,
                    self.simple_filter,
                    level,
                    interior.max(1),
                    hev,
                    inner,
                );
            }
        }
    }
}

fn transform_4x4(
    b: &mut [i32],
    row_add: i32,
    step: impl Fn(i32, i32, i32, i32, i32, u32) -> [i32; 4],
) {
    for i in 0..4 {
        let [v0, v1, v2, v3] = step(b[i], b[4 + i], b[8 + i], b[12 + i], 0, 0);
        (b[i], b[4 + i], b[8 + i], b[12 + i]) = (v0, v1, v2, v3);
    }
    for r in b.as_chunks_mut::<4>().0 {
        *r = step(r[0], r[1], r[2], r[3], row_add, 3);
    }
}

#[allow(clippy::too_many_arguments)]
fn predict_plane<const SIZE: usize, const STRIDE: usize>(
    ws: &mut [u8],
    plane: &mut [u8],
    bw: usize,
    top: &mut [u8],
    left: &mut [u8],
    (col, row): (usize, usize),
    mode: u8,
    first: usize,
    intra: &[u8; 16],
    coeffs: &[i32; 384],
) {
    if row == 0 {
        ws[1..STRIDE].fill(127);
    } else {
        ws[1..=SIZE].copy_from_slice(&top[col * SIZE..][..SIZE]);
        if STRIDE > SIZE + 1 {
            let s = col * SIZE;
            if col == bw / SIZE - 1 {
                ws[1 + SIZE..STRIDE].fill(top[s + SIZE - 1]);
            } else {
                ws[1 + SIZE..STRIDE].copy_from_slice(&top[s + SIZE..s + SIZE + 4]);
            }
        }
    }
    if STRIDE > SIZE + 1 {
        for i in 1 + SIZE..STRIDE {
            for r in [4, 8, 12] {
                ws[r * STRIDE + i] = ws[i];
            }
        }
    }
    for y in 0..SIZE {
        ws[(y + 1) * STRIDE] = if col == 0 { 129 } else { left[y + 1] };
    }
    ws[0] = if row == 0 {
        127
    } else if col == 0 {
        129
    } else {
        left[0]
    };
    match mode {
        1 => {
            let (above, rest) = ws.split_at_mut(STRIDE);
            for r in rest.chunks_exact_mut(STRIDE).take(SIZE) {
                r[1..=SIZE].copy_from_slice(&above[1..=SIZE]);
            }
        }
        2 => {
            for r in ws.chunks_exact_mut(STRIDE).skip(1).take(SIZE) {
                let v = r[0];
                r[1..=SIZE].fill(v);
            }
        }
        3 => predict_tm(ws, SIZE, 1, 1, STRIDE),
        0 => predict_dc(ws, SIZE, STRIDE, row != 0, col != 0),
        _ => {
            for y in 0..4 {
                for x in 0..4 {
                    let (i, x0, y0) = (x + y * 4, 1 + x * 4, 1 + y * 4);
                    predict_subblock(ws, intra[i], x0, y0, STRIDE);
                    add_residue(ws, &coeffs[i * 16..][..16], y0, x0, STRIDE);
                }
            }
        }
    }
    if mode != 4 {
        let grid = SIZE / 4;
        for y in 0..grid {
            for x in 0..grid {
                add_residue(
                    ws,
                    &coeffs[(first + x + y * grid) * 16..][..16],
                    1 + y * 4,
                    1 + x * 4,
                    STRIDE,
                );
            }
        }
    }
    left[0] = ws[SIZE];
    for (i, v) in left[1..=SIZE].iter_mut().enumerate() {
        *v = ws[(i + 1) * STRIDE + SIZE];
    }
    top[col * SIZE..][..SIZE].copy_from_slice(&ws[SIZE * STRIDE + 1..][..SIZE]);
    for y in 0..SIZE {
        plane[(row * SIZE + y) * bw + col * SIZE..][..SIZE]
            .copy_from_slice(&ws[(1 + y) * STRIDE + 1..][..SIZE]);
    }
}

fn add_residue(ws: &mut [u8], residue: &[i32], y0: usize, x0: usize, stride: usize) {
    for (r, vals) in residue.as_chunks::<4>().0.iter().enumerate() {
        let s = (y0 + r) * stride + x0;
        for (px, &v) in ws[s..s + 4].iter_mut().zip(vals) {
            *px = (v + i32::from(*px)).clamp(0, 255) as u8;
        }
    }
}

fn predict_dc(ws: &mut [u8], size: usize, stride: usize, above: bool, left: bool) {
    let (mut sum, mut shift) = (0u32, if size == 8 { 2 } else { 3 });
    if left {
        sum += (0..size)
            .map(|y| u32::from(ws[(y + 1) * stride]))
            .sum::<u32>();
        shift += 1;
    }
    if above {
        sum += ws[1..=size].iter().map(|&v| u32::from(v)).sum::<u32>();
        shift += 1;
    }
    let val = if !left && !above {
        128
    } else {
        (sum + (1 << (shift - 1))) >> shift
    } as u8;
    for y in 0..size {
        ws[1 + stride * (y + 1)..][..size].fill(val);
    }
}

fn predict_tm(ws: &mut [u8], size: usize, x0: usize, y0: usize, stride: usize) {
    let corner = i32::from(ws[(y0 - 1) * stride + x0 - 1]);
    let above = (y0 - 1) * stride + x0;
    for y in 0..size {
        let row = (y0 + y) * stride;
        let dl = i32::from(ws[row + x0 - 1]) - corner;
        for x in 0..size {
            ws[row + x0 + x] = (dl + i32::from(ws[above + x])).clamp(0, 255) as u8;
        }
    }
}

const fn avg3(a: u8, b: u8, c: u8) -> u8 {
    ((a as u16 + 2 * b as u16 + c as u16 + 2) >> 2) as u8
}

const fn avg2(a: u8, b: u8) -> u8 {
    ((a as u16 + b as u16 + 1) >> 1) as u8
}

fn predict_subblock(ws: &mut [u8], mode: u8, x0: usize, y0: usize, stride: usize) {
    if mode == 1 {
        predict_tm(ws, 4, x0, y0, stride);
        return;
    }
    let tr = (y0 - 1) * stride + x0;
    let t: [u8; 8] = core::array::from_fn(|i| ws[tr + i]);
    let c = ws[tr - 1];
    let l: [u8; 4] = core::array::from_fn(|i| ws[(y0 + i) * stride + x0 - 1]);
    let e = [l[3], l[2], l[1], l[0], c, t[0], t[1], t[2], t[3]];
    let block: [[u8; 4]; 4] = match mode {
        0 => {
            let sum: u32 = t[..4].iter().chain(&l).map(|&v| u32::from(v)).sum();
            [[((sum + 4) >> 3) as u8; 4]; 4]
        }
        2 => {
            [core::array::from_fn(|i| {
                avg3(e[4 + i], e[5 + i], if i < 3 { e[6 + i] } else { t[4] })
            }); 4]
        }
        3 => {
            let v = [
                avg3(c, l[0], l[1]),
                avg3(l[0], l[1], l[2]),
                avg3(l[1], l[2], l[3]),
                avg3(l[2], l[3], l[3]),
            ];
            core::array::from_fn(|r| [v[r]; 4])
        }
        4 => {
            let v: [u8; 7] = core::array::from_fn(|i| avg3(t[i], t[i + 1], t[(i + 2).min(7)]));
            core::array::from_fn(|r| [v[r], v[r + 1], v[r + 2], v[r + 3]])
        }
        5 => {
            let v: [u8; 7] = core::array::from_fn(|i| avg3(e[i], e[i + 1], e[i + 2]));
            core::array::from_fn(|r| [v[3 - r], v[4 - r], v[5 - r], v[6 - r]])
        }
        6 => {
            let a2: [u8; 4] = core::array::from_fn(|i| avg2(e[4 + i], e[5 + i]));
            let a3: [u8; 6] = core::array::from_fn(|i| avg3(e[1 + i], e[2 + i], e[3 + i]));
            [
                a2,
                [a3[2], a3[3], a3[4], a3[5]],
                [a3[1], a2[0], a2[1], a2[2]],
                [a3[0], a3[2], a3[3], a3[4]],
            ]
        }
        7 => {
            let a2: [u8; 4] = core::array::from_fn(|i| avg2(t[i], t[i + 1]));
            let a3: [u8; 6] = core::array::from_fn(|i| avg3(t[i], t[i + 1], t[i + 2]));
            [
                a2,
                [a3[0], a3[1], a3[2], a3[3]],
                [a2[1], a2[2], a2[3], a3[4]],
                [a3[1], a3[2], a3[3], a3[5]],
            ]
        }
        8 => {
            let a2: [u8; 4] = core::array::from_fn(|i| avg2(e[i], e[i + 1]));
            let a3: [u8; 6] = core::array::from_fn(|i| avg3(e[i], e[i + 1], e[i + 2]));
            [
                [a2[3], a3[3], a3[4], a3[5]],
                [a2[2], a3[2], a2[3], a3[3]],
                [a2[1], a3[1], a2[2], a3[2]],
                [a2[0], a3[0], a2[1], a3[1]],
            ]
        }
        _ => {
            let ext = [l[0], l[1], l[2], l[3], l[3], l[3]];
            let a2: [u8; 3] = core::array::from_fn(|i| avg2(ext[i], ext[i + 1]));
            let a3: [u8; 3] = core::array::from_fn(|i| avg3(ext[i], ext[i + 1], ext[i + 2]));
            [
                [a2[0], a3[0], a2[1], a3[1]],
                [a2[1], a3[1], a2[2], a3[2]],
                [a2[2], a3[2], l[3], l[3]],
                [l[3]; 4],
            ]
        }
    };
    for (r, row) in block.iter().enumerate() {
        ws[(y0 + r) * stride + x0..][..4].copy_from_slice(row);
    }
}
