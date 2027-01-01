use crate::{
    block::BLOCK_SIZE_MAX,
    error::{Error, Result},
};

pub const ZSTD_MAGIC_NUMBER: u32 = 0xFD2F_B528;
pub const SKIPPABLE_MAGIC_BASE: u32 = 0x184D_2A50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Format {
    #[default]
    Zstd1,
    Zstd1Magicless,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameHeader {
    Zstandard(ZstandardFrameHeader),
    Skippable(SkippableFrame),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZstandardFrameHeader {
    pub header_size: usize,
    pub window_size: u64,
    pub block_size_max: u32,
    pub content_size: Option<u64>,
    pub dictionary_id: Option<u32>,
    pub checksum: bool,
    pub single_segment: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SkippableFrame {
    pub header_size: usize,
    pub magic_variant: u8,
    pub size: u32,
}

pub fn parse_frame_header(src: &[u8]) -> Result<FrameHeader> {
    parse_frame_header_with_format(src, Format::Zstd1)
}

pub fn parse_frame_header_with_format(src: &[u8], format: Format) -> Result<FrameHeader> {
    if format == Format::Zstd1Magicless {
        return parse_zstandard_frame_header(src, 0);
    }
    if src.len() < 4 {
        return Err(Error::UnexpectedEof);
    }
    let magic = read_u32_le(&src[..4]);
    if magic == ZSTD_MAGIC_NUMBER {
        parse_zstandard_frame_header(src, 4)
    } else if (magic & 0xFFFF_FFF0) == SKIPPABLE_MAGIC_BASE {
        if src.len() < 8 {
            return Err(Error::UnexpectedEof);
        }
        Ok(FrameHeader::Skippable(SkippableFrame {
            header_size: 8,
            magic_variant: (magic - SKIPPABLE_MAGIC_BASE) as u8,
            size: read_u32_le(&src[4..8]),
        }))
    } else {
        Err(Error::BadMagic(magic))
    }
}

pub(crate) const fn read_u24_le(src: &[u8]) -> u32 {
    (src[0] as u32) | ((src[1] as u32) << 8) | ((src[2] as u32) << 16)
}

pub(crate) const fn read_u32_le(src: &[u8]) -> u32 {
    u32::from_le_bytes([src[0], src[1], src[2], src[3]])
}

fn parse_zstandard_frame_header(src: &[u8], magic_size: usize) -> Result<FrameHeader> {
    let &descriptor = src.get(magic_size).ok_or(Error::UnexpectedEof)?;
    if descriptor & (1 << 3) != 0 {
        return Err(Error::Corruption("frame header reserved bit is set"));
    }
    let single_segment = descriptor & (1 << 5) != 0;
    let checksum = descriptor & (1 << 2) != 0;
    let dict_id_size = [0usize, 1, 2, 4][usize::from(descriptor & 0x3)];
    let fcs_size = match descriptor >> 6 {
        0 => usize::from(single_segment),
        1 => 2,
        2 => 4,
        _ => 8,
    };
    let mut pos = magic_size + 1;
    let mut window_size = 0u64;
    if !single_segment {
        let wd = *src.get(pos).ok_or(Error::UnexpectedEof)?;
        pos += 1;
        let base = 1u64 << (10 + u64::from(wd >> 3));
        window_size = base + (base / 8) * u64::from(wd & 0x7);
    }
    let dictionary_id = if dict_id_size == 0 {
        None
    } else {
        let field = src
            .get(pos..pos + dict_id_size)
            .ok_or(Error::UnexpectedEof)?;
        pos += dict_id_size;
        let value = match dict_id_size {
            1 => u32::from(field[0]),
            2 => u32::from(u16::from_le_bytes([field[0], field[1]])),
            _ => read_u32_le(field),
        };
        (value != 0).then_some(value)
    };
    let content_size = if fcs_size == 0 {
        None
    } else {
        let field = src.get(pos..pos + fcs_size).ok_or(Error::UnexpectedEof)?;
        pos += fcs_size;
        Some(match fcs_size {
            1 => u64::from(field[0]),
            2 => u64::from(u16::from_le_bytes([field[0], field[1]])) + 256,
            4 => u64::from(read_u32_le(field)),
            _ => u64::from_le_bytes(field.try_into().unwrap()),
        })
    };
    if single_segment {
        window_size = content_size.ok_or(Error::Corruption(
            "single-segment frames must include a content size",
        ))?;
    }
    Ok(FrameHeader::Zstandard(ZstandardFrameHeader {
        header_size: pos,
        window_size,
        block_size_max: window_size.min(BLOCK_SIZE_MAX as u64) as u32,
        content_size,
        dictionary_id,
        checksum,
        single_segment,
    }))
}
