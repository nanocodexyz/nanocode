use super::lzma::{DICT_SIZE_MIN, decode_lclppb, decoder_options, encode_lclppb, round_dict_size};
use super::stream::{
    BcjArchitecture, Coder, Error, FILTER_ID_ARM, FILTER_ID_ARM64, FILTER_ID_ARMTHUMB,
    FILTER_ID_DELTA, FILTER_ID_IA64, FILTER_ID_LZMA1, FILTER_ID_LZMA2, FILTER_ID_POWERPC,
    FILTER_ID_RISCV, FILTER_ID_SPARC, FILTER_ID_X86, Filter, LC_DEFAULT, LP_DEFAULT, PB_DEFAULT,
};
use super::{bcj, delta, lzma_dec, lzma_enc};

pub(crate) const VLI_MAX: u64 = u64::MAX / 2;
pub(crate) const FILTERS_MAX: usize = 4;
pub(crate) const MEMUSAGE_BASE_BYTES: u64 = 1 << 15;
const FILTER_ID_RESERVED_START: u64 = 1 << 62;

pub(crate) const fn vli_size(value: u64) -> usize {
    assert!(value <= VLI_MAX);
    let mut bytes = 1;
    let mut rest = value >> 7;
    while rest != 0 {
        rest >>= 7;
        bytes += 1;
    }
    bytes
}

pub(crate) fn vli_decode(
    value: &mut u64,
    vpos: &mut usize,
    input: &[u8],
    pos: &mut usize,
) -> Result<bool, Error> {
    if *vpos == 0 {
        *value = 0;
    }
    while *pos < input.len() {
        let b = input[*pos];
        *pos += 1;
        *value += u64::from(b & 0x7F) << (*vpos * 7);
        *vpos += 1;
        if b & 0x80 == 0 {
            return if b == 0 && *vpos > 1 {
                Err(Error::Data)
            } else {
                Ok(true)
            };
        }
        if *vpos == 9 {
            return Err(Error::Data);
        }
    }
    Ok(false)
}

pub(crate) fn vli_decode_whole(input: &[u8], pos: &mut usize) -> Result<u64, Error> {
    if *pos >= input.len() {
        return Err(Error::Data);
    }
    let (mut val, mut vpos) = (0, 0);
    if vli_decode(&mut val, &mut vpos, input, pos)? {
        Ok(val)
    } else {
        Err(Error::Data)
    }
}

pub(crate) fn vli_encode_whole(mut val: u64, out: &mut [u8], pos: &mut usize) {
    assert!(val <= VLI_MAX);
    while val >= 0x80 {
        out[*pos] = (val as u8 & 0x7F) | 0x80;
        *pos += 1;
        val >>= 7;
    }
    out[*pos] = val as u8;
    *pos += 1;
}

const BCJ_IDS: [(u64, BcjArchitecture); 8] = [
    (FILTER_ID_X86, BcjArchitecture::X86),
    (FILTER_ID_POWERPC, BcjArchitecture::PowerPc),
    (FILTER_ID_IA64, BcjArchitecture::Ia64),
    (FILTER_ID_ARM, BcjArchitecture::Arm),
    (FILTER_ID_ARMTHUMB, BcjArchitecture::ArmThumb),
    (FILTER_ID_SPARC, BcjArchitecture::Sparc),
    (FILTER_ID_ARM64, BcjArchitecture::Arm64),
    (FILTER_ID_RISCV, BcjArchitecture::RiscV),
];

const fn filter_id(filter: &Filter) -> u64 {
    match filter {
        Filter::Lzma1(_) => FILTER_ID_LZMA1,
        Filter::Lzma2(_) => FILTER_ID_LZMA2,
        Filter::Delta { .. } => FILTER_ID_DELTA,
        Filter::Bcj { architecture, .. } => {
            let mut i = 0;
            while i < BCJ_IDS.len() {
                if BCJ_IDS[i].1 as u8 == *architecture as u8 {
                    return BCJ_IDS[i].0;
                }
                i += 1;
            }
            unreachable!()
        }
    }
}

fn read_u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

pub(crate) fn decode_flags(input: &[u8], pos: &mut usize) -> Result<Filter, Error> {
    let id = vli_decode_whole(input, pos)?;
    if id >= FILTER_ID_RESERVED_START {
        return Err(Error::Data);
    }
    let plen = vli_decode_whole(input, pos)?;
    if ((input.len() - *pos) as u64) < plen {
        return Err(Error::Data);
    }
    let plen = plen as usize;
    let props = &input[*pos..*pos + plen];
    *pos += plen;
    if let Some(&(_, architecture)) = BCJ_IDS.iter().find(|&&(fid, _)| fid == id) {
        let start_offset = match props.len() {
            0 => 0,
            4 => read_u32_le(props),
            _ => return Err(Error::Options),
        };
        return Ok(Filter::Bcj {
            architecture,
            start_offset,
        });
    }
    match id {
        FILTER_ID_LZMA1 if props.len() == 5 => {
            let (lc, lp, pb) = decode_lclppb(props[0]).ok_or(Error::Options)?;
            Ok(Filter::Lzma1(decoder_options(
                read_u32_le(&props[1..]),
                lc,
                lp,
                pb,
            )))
        }
        FILTER_ID_LZMA2 if props.len() == 1 && props[0] <= 40 => {
            let p = props[0];
            let dict = if p == 40 {
                u32::MAX
            } else {
                (2 | u32::from(p & 1)) << (u32::from(p) / 2 + 11)
            };
            Ok(Filter::Lzma2(decoder_options(
                dict, LC_DEFAULT, LP_DEFAULT, PB_DEFAULT,
            )))
        }
        FILTER_ID_DELTA if props.len() == 1 => Ok(Filter::Delta {
            distance: u32::from(props[0]) + 1,
        }),
        _ => Err(Error::Options),
    }
}

pub(crate) fn flags_size(filter: &Filter) -> Result<usize, Error> {
    let id = filter_id(filter);
    if id >= FILTER_ID_RESERVED_START {
        return Err(Error::Program);
    }
    let plen = match filter {
        Filter::Lzma1(_) => 5,
        Filter::Lzma2(_) | Filter::Delta { .. } => 1,
        Filter::Bcj {
            start_offset: 0, ..
        } => 0,
        Filter::Bcj { .. } => 4,
    };
    Ok(plen + vli_size(id) + vli_size(plen as u64))
}

pub(crate) fn encode_flags(filter: &Filter, out: &mut [u8], pos: &mut usize) {
    vli_encode_whole(filter_id(filter), out, pos);
    let mut props = [0u8; 5];
    let plen = match filter {
        Filter::Lzma1(o) => {
            props[0] = encode_lclppb(o).expect("valid");
            props[1..].copy_from_slice(&o.dict_size.to_le_bytes());
            5
        }
        Filter::Lzma2(o) => {
            let r = round_dict_size(o.dict_size.max(DICT_SIZE_MIN));
            props[0] = if r == u32::MAX {
                40
            } else {
                let v = r + 1;
                let bits = 31 - v.leading_zeros();
                (bits * 2 + ((v >> (bits - 1)) & 1) - 24) as u8
            };
            1
        }
        Filter::Delta { distance } => {
            props[0] = (distance - 1) as u8;
            1
        }
        Filter::Bcj {
            start_offset: 0, ..
        } => 0,
        Filter::Bcj { start_offset, .. } => {
            props[..4].copy_from_slice(&start_offset.to_le_bytes());
            4
        }
    };
    vli_encode_whole(plen as u64, out, pos);
    out[*pos..*pos + plen].copy_from_slice(&props[..plen]);
    *pos += plen;
}

pub(crate) fn validate_chain(filters: &[Filter]) -> Result<(), Error> {
    let Some((last, others)) = filters.split_last() else {
        return Err(Error::Program);
    };
    if filters.len() > FILTERS_MAX || !last.is_lzma() || others.iter().any(Filter::is_lzma) {
        return Err(Error::Options);
    }
    Ok(())
}

const fn validate_options(filter: &Filter) -> Result<(), Error> {
    match *filter {
        Filter::Delta { distance } => delta::validate(distance),
        Filter::Bcj {
            architecture,
            start_offset,
        } => bcj::validate(architecture, start_offset),
        Filter::Lzma1(_) | Filter::Lzma2(_) => Ok(()),
    }
}

pub(crate) fn raw_decoder(filters: &[Filter]) -> Result<Coder, Error> {
    validate_chain(filters)?;
    let (last, others) = filters.split_last().expect("validated");
    for f in others {
        validate_options(f)?;
    }
    let mut coder = match last {
        Filter::Lzma1(o) => lzma_dec::lzma1_decoder(o, None, true)?,
        Filter::Lzma2(o) => lzma_dec::lzma2_decoder(o)?,
        _ => unreachable!(),
    };
    for f in others.iter().rev() {
        coder = match *f {
            Filter::Delta { distance } => delta::decoder(distance, coder)?,
            Filter::Bcj {
                architecture,
                start_offset,
            } => bcj::decoder(architecture, start_offset, coder)?,
            _ => unreachable!(),
        };
    }
    Ok(coder)
}

pub(crate) fn raw_encoder(filters: &[Filter]) -> Result<Coder, Error> {
    validate_chain(filters)?;
    let (last, others) = filters.split_last().expect("validated");
    let make_lzma = |next| match last {
        Filter::Lzma1(o) => lzma_enc::lzma1_encoder(o, next),
        Filter::Lzma2(o) => lzma_enc::lzma2_encoder(o, next),
        _ => unreachable!(),
    };
    if let Some(err) = others.iter().rev().find_map(|f| validate_options(f).err()) {
        make_lzma(None)?;
        return Err(err);
    }
    let mut next = None;
    for f in others {
        next = Some(match *f {
            Filter::Delta { distance } => delta::encoder(distance, next.take())?,
            Filter::Bcj {
                architecture,
                start_offset,
            } => bcj::encoder(architecture, start_offset, next.take())?,
            _ => unreachable!(),
        });
    }
    make_lzma(next)
}

pub(crate) fn raw_decoder_memusage(filters: &[Filter]) -> Option<u64> {
    validate_chain(filters).ok()?;
    let mut total = MEMUSAGE_BASE_BYTES;
    for f in filters {
        total += match f {
            Filter::Lzma1(o) => lzma_dec::lzma1_decoder_memusage(o)?,
            Filter::Lzma2(o) => lzma_dec::lzma2_decoder_memusage(o),
            Filter::Delta { .. } => delta::MEMUSAGE_BYTES,
            Filter::Bcj { .. } => 1024,
        };
    }
    Some(total)
}
