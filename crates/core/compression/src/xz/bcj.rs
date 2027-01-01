use alloc::boxed::Box;

use super::stream::{Action, BcjArchitecture, Code, Coder, Error, Status, buffer_copy};

const X86_MASK_TO_BIT: [u32; 5] = [0, 1, 2, 2, 3];
const IA64_BRANCH_TABLE: [u32; 32] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 6, 6, 0, 0, 7, 7, 4, 4, 0, 0, 4, 4, 0, 0,
];

const fn translate(encode: bool, value: u32, pos: u32) -> u32 {
    if encode {
        value.wrapping_add(pos)
    } else {
        value.wrapping_sub(pos)
    }
}

const fn is_far(b: u8) -> bool {
    b == 0x00 || b == 0xFF
}

fn read_le(buf: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]])
}

fn read_be(buf: &[u8], pos: usize) -> u32 {
    u32::from_be_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]])
}

fn code_x86(
    prev_mask: &mut u32,
    prev_pos: &mut u32,
    now_pos: u32,
    enc: bool,
    buf: &mut [u8],
) -> usize {
    if buf.len() < 5 {
        return 0;
    }
    let (mut mask, mut ppos) = (*prev_mask, *prev_pos);
    if now_pos.wrapping_sub(ppos) > 5 {
        ppos = now_pos.wrapping_sub(5);
    }
    let limit = buf.len() - 5;
    let mut pos = 0;
    while pos <= limit {
        let Some(found) = buf[pos..=limit].iter().position(|&b| b & 0xFE == 0xE8) else {
            pos = limit + 1;
            break;
        };
        pos += found;
        let cur = now_pos.wrapping_add(pos as u32);
        let offset = cur.wrapping_sub(ppos);
        ppos = cur;
        if offset > 5 {
            mask = 0;
        } else {
            for _ in 0..offset {
                mask = (mask & 0x77) << 1;
            }
        }
        let high = buf[pos + 4];
        let idx = mask >> 1;
        if is_far(high) && idx <= 4 && idx != 3 {
            let pc = cur.wrapping_add(5);
            let mut dst = translate(enc, read_le(buf, pos + 1), pc);
            if mask != 0 {
                let shift = 24 - X86_MASK_TO_BIT[idx as usize] * 8;
                if is_far((dst >> shift) as u8) {
                    dst = translate(enc, dst ^ ((1u32 << (shift + 8)) - 1), pc);
                }
            }
            let mut out = dst.to_le_bytes();
            out[3] = (!(((dst >> 24) & 1).wrapping_sub(1))) as u8;
            buf[pos + 1..pos + 5].copy_from_slice(&out);
            pos += 5;
            mask = 0;
        } else {
            pos += 1;
            mask |= 0x01 | if is_far(high) { 0x10 } else { 0 };
        }
    }
    (*prev_mask, *prev_pos) = (mask, ppos);
    pos
}

fn code_word4(arch: BcjArchitecture, now_pos: u32, enc: bool, buf: &mut [u8]) -> usize {
    let (chunks, _) = buf.as_chunks_mut::<4>();
    for (i, c) in chunks.iter_mut().enumerate() {
        let pc = now_pos.wrapping_add((i * 4) as u32);
        match arch {
            BcjArchitecture::PowerPc if c[0] >> 2 == 0x12 && c[3] & 3 == 1 => {
                let src = u32::from_be_bytes([c[0] & 3, c[1], c[2], c[3] & !3]);
                let dst = translate(enc, src, pc);
                let b = dst.to_be_bytes();
                *c = [
                    (0x48 | ((dst >> 24) & 3)) as u8,
                    b[1],
                    b[2],
                    (c[3] & 3) | b[3],
                ];
            }
            BcjArchitecture::Arm if c[3] == 0xEB => {
                let src = u32::from_le_bytes([c[0], c[1], c[2], 0]) << 2;
                let dst = translate(enc, src, pc.wrapping_add(8)) >> 2;
                c[..3].copy_from_slice(&dst.to_le_bytes()[..3]);
            }
            BcjArchitecture::Sparc
                if (c[0] == 0x40 && c[1] & 0xC0 == 0) || (c[0] == 0x7F && c[1] & 0xC0 == 0xC0) =>
            {
                let dst = translate(enc, u32::from_be_bytes(*c) << 2, pc) >> 2;
                let sign = 0u32.wrapping_sub((dst >> 22) & 1);
                *c = (((sign << 22) & 0x3FFF_FFFF) | (dst & 0x003F_FFFF) | 0x4000_0000)
                    .to_be_bytes();
            }
            BcjArchitecture::Arm64 => {
                let w = u32::from_le_bytes(*c);
                if w >> 26 == 0x25 {
                    *c = (0x9400_0000 | (translate(enc, w, pc >> 2) & 0x03FF_FFFF)).to_le_bytes();
                } else if w & 0x9F00_0000 == 0x9000_0000 {
                    let src = ((w >> 29) & 3) | ((w >> 3) & 0x001F_FFFC);
                    if src.wrapping_add(0x0002_0000) & 0x001C_0000 == 0 {
                        let dst = translate(enc, src, pc >> 12);
                        let out = (w & 0x9000_001F)
                            | ((dst & 3) << 29)
                            | ((dst & 0x0003_FFFC) << 3)
                            | (0u32.wrapping_sub(dst & 0x0002_0000) & 0x00E0_0000);
                        *c = out.to_le_bytes();
                    }
                }
            }
            _ => {}
        }
    }
    chunks.len() * 4
}

fn code_ia64(now_pos: u32, enc: bool, buf: &mut [u8]) -> usize {
    let (bundles, _) = buf.as_chunks_mut::<16>();
    for (i, bundle) in bundles.iter_mut().enumerate() {
        let mask = IA64_BRANCH_TABLE[usize::from(bundle[0] & 0x1F)];
        let bpos = now_pos.wrapping_add((i * 16) as u32);
        for slot in 0..3u32 {
            if mask >> slot & 1 == 0 {
                continue;
            }
            let bit_pos = 5 + slot * 41;
            let (bpos_idx, shift) = ((bit_pos / 8) as usize, bit_pos & 7);
            let mut word = [0u8; 8];
            word[..6].copy_from_slice(&bundle[bpos_idx..bpos_idx + 6]);
            let mut inst = u64::from_le_bytes(word);
            let mut norm = inst >> shift;
            if (norm >> 37) & 0x0F != 5 || (norm >> 9) & 7 != 0 {
                continue;
            }
            let src = ((((norm >> 13) & 0x000F_FFFF) | (((norm >> 36) & 1) << 20)) as u32) << 4;
            let dst = translate(enc, src, bpos) >> 4;
            norm = (norm & !(0x008F_FFFF_u64 << 13))
                | (u64::from(dst & 0x000F_FFFF) << 13)
                | (u64::from(dst & 0x0010_0000) << 16);
            inst = (inst & ((1u64 << shift) - 1)) | (norm << shift);
            bundle[bpos_idx..bpos_idx + 6].copy_from_slice(&inst.to_le_bytes()[..6]);
        }
    }
    bundles.len() * 16
}

fn code_armthumb(now_pos: u32, enc: bool, buf: &mut [u8]) -> usize {
    if buf.len() < 4 {
        return 0;
    }
    let mut pos = 0;
    while pos <= buf.len() - 4 {
        let c = &mut buf[pos..pos + 4];
        if c[1] & 0xF8 == 0xF0 && c[3] & 0xF8 == 0xF8 {
            let src = (((u32::from(c[1]) & 7) << 19)
                | (u32::from(c[0]) << 11)
                | ((u32::from(c[3]) & 7) << 8)
                | u32::from(c[2]))
                << 1;
            let dst = translate(enc, src, now_pos.wrapping_add((pos + 4) as u32)) >> 1;
            c[1] = (0xF0 | ((dst >> 19) & 7)) as u8;
            c[0] = (dst >> 11) as u8;
            c[3] = (0xF8 | ((dst >> 8) & 7)) as u8;
            c[2] = dst as u8;
            pos += 2;
        }
        pos += 2;
    }
    pos
}

fn code_riscv(now_pos: u32, enc: bool, buf: &mut [u8]) -> usize {
    if buf.len() < 8 {
        return 0;
    }
    let mut pos = 0;
    while pos <= buf.len() - 8 {
        let first = buf[pos];
        if first == 0xEF && buf[pos + 1] & 0x0D == 0 {
            let pc = now_pos.wrapping_add(pos as u32);
            let (b1, b2, b3) = (
                u32::from(buf[pos + 1]),
                u32::from(buf[pos + 2]),
                u32::from(buf[pos + 3]),
            );
            if enc {
                let a = (((b1 & 0xF0) << 8)
                    | ((b2 & 0x0F) << 16)
                    | ((b2 & 0x10) << 7)
                    | ((b2 & 0xE0) >> 4)
                    | ((b3 & 0x7F) << 4)
                    | ((b3 & 0x80) << 13))
                    .wrapping_add(pc);
                buf[pos + 1] = ((b1 & 0x0F) | ((a >> 13) & 0xF0)) as u8;
                buf[pos + 2] = (a >> 9) as u8;
                buf[pos + 3] = (a >> 1) as u8;
            } else {
                let a = (((b1 & 0xF0) << 13) | (b2 << 9) | (b3 << 1)).wrapping_sub(pc);
                buf[pos + 1] = ((b1 & 0x0F) | ((a >> 8) & 0xF0)) as u8;
                buf[pos + 2] = (((a >> 16) & 0x0F) | ((a >> 7) & 0x10) | ((a << 4) & 0xE0)) as u8;
                buf[pos + 3] = (((a >> 4) & 0x7F) | ((a >> 13) & 0x80)) as u8;
            }
            pos += 4;
        } else if u32::from(first) & 0x7F == 0x17 {
            let inst = read_le(buf, pos);
            if inst & 0x0E80 != 0 {
                let second = read_le(buf, pos + 4);
                if ((inst << 8) ^ second.wrapping_sub(3)) & 0x000F_8003 != 0 {
                    pos += 6;
                    continue;
                }
                buf[pos..pos + 4]
                    .copy_from_slice(&(0x17 | (2 << 7) | (second << 12)).to_le_bytes());
                let bytes = if enc {
                    (inst & 0xFFFF_F000)
                        .wrapping_add((second >> 20).wrapping_sub((second >> 19) & 0x1000))
                        .wrapping_add(now_pos.wrapping_add(pos as u32))
                        .to_be_bytes()
                } else {
                    (inst & 0xFFFF_F000)
                        .wrapping_add(second >> 20)
                        .to_le_bytes()
                };
                buf[pos + 4..pos + 8].copy_from_slice(&bytes);
                pos += 8;
            } else {
                let rs1 = inst >> 27;
                if inst.wrapping_sub(0x3117) << 18 >= rs1 & 0x1D {
                    pos += 4;
                    continue;
                }
                let (w0, w1) = if enc {
                    let fa = read_le(buf, pos + 4);
                    (
                        0x17 | (rs1 << 7) | (fa & 0xFFFF_F000),
                        (inst >> 12) | (fa << 20),
                    )
                } else {
                    let a = read_be(buf, pos + 4).wrapping_sub(now_pos.wrapping_add(pos as u32));
                    (
                        0x17 | (rs1 << 7) | (a.wrapping_add(0x800) & 0xFFFF_F000),
                        (inst >> 12) | (a << 20),
                    )
                };
                buf[pos..pos + 4].copy_from_slice(&w0.to_le_bytes());
                buf[pos + 4..pos + 8].copy_from_slice(&w1.to_le_bytes());
                pos += 8;
            }
        } else {
            pos += 2;
        }
    }
    pos
}

struct SimpleCoder {
    next: Option<Coder>,
    arch: BcjArchitecture,
    encode: bool,
    end: bool,
    x86_mask: u32,
    x86_pos: u32,
    now_pos: u32,
    allocated: usize,
    pos: usize,
    filtered: usize,
    size: usize,
    buf: [u8; 32],
}

impl SimpleCoder {
    fn pull(
        &mut self,
        input: &[u8],
        in_pos: &mut usize,
        out: &mut [u8],
        out_pos: &mut usize,
        action: Action,
    ) -> Result<Status, Error> {
        match &mut self.next {
            None => {
                buffer_copy(input, in_pos, out, out_pos);
                if action == Action::Finish && *in_pos == input.len() {
                    self.end = true;
                }
            }
            Some(next) => match next.code(input, in_pos, out, out_pos, action)? {
                Status::StreamEnd => self.end = true,
                Status::Ok => {}
                s => return Ok(s),
            },
        }
        Ok(Status::Ok)
    }

    fn apply_slice(&mut self, slice: &mut [u8]) -> usize {
        if slice.is_empty() {
            return 0;
        }
        let n = match self.arch {
            BcjArchitecture::X86 => code_x86(
                &mut self.x86_mask,
                &mut self.x86_pos,
                self.now_pos,
                self.encode,
                slice,
            ),
            BcjArchitecture::Ia64 => code_ia64(self.now_pos, self.encode, slice),
            BcjArchitecture::ArmThumb => code_armthumb(self.now_pos, self.encode, slice),
            BcjArchitecture::RiscV => code_riscv(self.now_pos, self.encode, slice),
            arch => code_word4(arch, self.now_pos, self.encode, slice),
        };
        self.now_pos = self.now_pos.wrapping_add(n as u32);
        n
    }
}

impl Code for SimpleCoder {
    fn code(
        &mut self,
        input: &[u8],
        in_pos: &mut usize,
        output: &mut [u8],
        out_pos: &mut usize,
        action: Action,
    ) -> Result<Status, Error> {
        if self.pos < self.filtered {
            buffer_copy(&self.buf[..self.filtered], &mut self.pos, output, out_pos);
            if self.pos < self.filtered {
                return Ok(Status::Ok);
            }
            if self.end {
                return Ok(Status::StreamEnd);
            }
        }
        self.filtered = 0;
        let buf_avail = self.size - self.pos;
        if output.len() - *out_pos > buf_avail || buf_avail == 0 {
            let start = *out_pos;
            output[start..start + buf_avail].copy_from_slice(&self.buf[self.pos..self.size]);
            *out_pos += buf_avail;
            let st = self.pull(input, in_pos, output, out_pos, action)?;
            if st != Status::Ok {
                return Ok(st);
            }
            let filtered = self.apply_slice(&mut output[start..*out_pos]);
            let unfiltered = (*out_pos - start) - filtered;
            self.pos = 0;
            self.size = if self.end { 0 } else { unfiltered };
            if !self.end && unfiltered > 0 {
                *out_pos -= unfiltered;
                self.buf[..unfiltered].copy_from_slice(&output[*out_pos..*out_pos + unfiltered]);
            }
        } else if self.pos > 0 {
            self.buf.copy_within(self.pos..self.size, 0);
            self.size -= self.pos;
            self.pos = 0;
        }
        if self.size > 0 {
            let (mut size, alloc, mut tmp) = (self.size, self.allocated, self.buf);
            let st = self.pull(input, in_pos, &mut tmp[..alloc], &mut size, action)?;
            if st != Status::Ok {
                (self.buf, self.size) = (tmp, size);
                return Ok(st);
            }
            let filtered = self.apply_slice(&mut tmp[..size]);
            (self.buf, self.size) = (tmp, size);
            self.filtered = if self.end { self.size } else { filtered };
            buffer_copy(&self.buf[..self.filtered], &mut self.pos, output, out_pos);
        }
        Ok(if self.end && self.pos == self.size {
            Status::StreamEnd
        } else {
            Status::Ok
        })
    }
}

pub(crate) const fn validate(arch: BcjArchitecture, start_offset: u32) -> Result<(), Error> {
    let align = match arch {
        BcjArchitecture::X86 => 1,
        BcjArchitecture::ArmThumb | BcjArchitecture::RiscV => 2,
        BcjArchitecture::Ia64 => 16,
        _ => 4,
    };
    if start_offset & (align - 1) != 0 {
        Err(Error::Options)
    } else {
        Ok(())
    }
}

fn new_coder(
    arch: BcjArchitecture,
    start_offset: u32,
    encode: bool,
    next: Option<Coder>,
) -> Result<Coder, Error> {
    validate(arch, start_offset)?;
    let max_unfiltered = match arch {
        BcjArchitecture::X86 => 5,
        BcjArchitecture::Ia64 => 16,
        BcjArchitecture::RiscV => 8,
        _ => 4,
    };
    Ok(Box::new(SimpleCoder {
        next,
        arch,
        encode,
        end: false,
        x86_mask: 0,
        x86_pos: 0u32.wrapping_sub(5),
        now_pos: start_offset,
        allocated: 2 * max_unfiltered,
        pos: 0,
        filtered: 0,
        size: 0,
        buf: [0; 32],
    }))
}

pub(crate) fn decoder(
    arch: BcjArchitecture,
    start_offset: u32,
    next: Coder,
) -> Result<Coder, Error> {
    new_coder(arch, start_offset, false, Some(next))
}

pub(crate) fn encoder(
    arch: BcjArchitecture,
    start_offset: u32,
    next: Option<Coder>,
) -> Result<Coder, Error> {
    new_coder(arch, start_offset, true, next)
}
