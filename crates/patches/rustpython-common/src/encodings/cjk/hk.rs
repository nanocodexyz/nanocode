use super::mappings_hk::{
    BIG5HKSCS_BMP_ENCMAP, BIG5HKSCS_DECMAP, BIG5HKSCS_NONBMP_ENCMAP, phint_0, phint_12130,
    phint_21924,
};
use super::mappings_tw::{BIG5_DECMAP, BIG5_ENCMAP};
use super::table::MULTIC;
use super::{DecodeOne, EncodeOne};

const PAIR_ENCODE_TABLE: [u16; 4] = [0x8862, 0x8864, 0x88a3, 0x88a5];

fn encoded(code: u16, consumed: usize) -> EncodeOne {
    let mut output = [0; 8];
    output[0] = (code >> 8) as u8;
    output[1] = code as u8;
    EncodeOne::Bytes(output, 2, consumed)
}

pub(super) fn encode_big5hkscs(input: &[u32], final_input: bool) -> EncodeOne {
    let c = input[0];
    if c < 0x80 {
        let mut output = [0; 8];
        output[0] = c as u8;
        return EncodeOne::Bytes(output, 1, 1);
    }

    let code = if c < 0x10000 {
        if let Some(mut code) = BIG5HKSCS_BMP_ENCMAP.encode(c) {
            if code == MULTIC {
                if input.len() >= 2 && c & 0xffdf == 0x00ca && input[1] & 0xfff7 == 0x0304 {
                    code = PAIR_ENCODE_TABLE[((c >> 4 | input[1] >> 3) & 3) as usize];
                    return encoded(code, 2);
                }
                if input.len() < 2 && !final_input {
                    return EncodeOne::Incomplete;
                }
                code = if c == 0x00ca { 0x8866 } else { 0x88a7 };
            }
            code
        } else if let Some(code) = BIG5_ENCMAP.encode(c) {
            code
        } else {
            return EncodeOne::Illegal(1);
        }
    } else if c < 0x20000 {
        return EncodeOne::Illegal(1);
    } else if c < 0x30000 {
        let Some(code) = BIG5HKSCS_NONBMP_ENCMAP.encode(c & 0xffff) else {
            return EncodeOne::Illegal(1);
        };
        code
    } else {
        return EncodeOne::Illegal(1);
    };
    encoded(code, 1)
}

fn bh2s(c1: u8, c2: u8) -> usize {
    usize::from(c1 - 0x87) * (0xfe - 0x40 + 1) + usize::from(c2 - 0x40)
}

pub(super) fn decode_big5hkscs(input: &[u8]) -> DecodeOne {
    let c = input[0];
    if c < 0x80 {
        return DecodeOne::Char(u32::from(c), 1);
    }
    if input.len() < 2 {
        return DecodeOne::Incomplete;
    }
    let c2 = input[1];

    let force_hkscs = (0xc6..=0xc8).contains(&c) && (c >= 0xc7 || c2 >= 0xa1);
    if !force_hkscs {
        if let Some(value) = BIG5_DECMAP.decode(c, c2) {
            return DecodeOne::Char(value, 2);
        }
    }

    if let Some(decoded) = BIG5HKSCS_DECMAP.decode(c, c2) {
        if c < 0x87 || c2 < 0x40 {
            debug_assert!(false, "mapping violates PyPy BIG5HKSCS bounds");
            return DecodeOne::Illegal(1);
        }
        let s = bh2s(c, c2);
        let (hints, relative) = if s <= bh2s(0xa0, 0xfe) {
            (phint_0(), s)
        } else if (bh2s(0xc6, 0xa1)..=bh2s(0xc8, 0xfe)).contains(&s) {
            (phint_12130(), s - bh2s(0xc6, 0xa1))
        } else if (bh2s(0xf9, 0xd6)..=bh2s(0xfe, 0xfe)).contains(&s) {
            (phint_21924(), s - bh2s(0xf9, 0xd6))
        } else {
            debug_assert!(false, "mapping violates PyPy BIG5HKSCS hint ranges");
            return DecodeOne::Illegal(1);
        };
        let value = if hints[relative >> 3] & (1 << (relative & 7)) != 0 {
            decoded | 0x20000
        } else {
            decoded
        };
        return DecodeOne::Char(value, 2);
    }

    match (u16::from(c) << 8) | u16::from(c2) {
        0x8862 => DecodeOne::Pair(0x00ca, 0x0304, 2),
        0x8864 => DecodeOne::Pair(0x00ca, 0x030c, 2),
        0x88a3 => DecodeOne::Pair(0x00ea, 0x0304, 2),
        0x88a5 => DecodeOne::Pair(0x00ea, 0x030c, 2),
        _ => DecodeOne::Illegal(1),
    }
}
