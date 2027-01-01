use core::ops::Range;

use crate::error::WebpError;
use crate::stream::Cursor;

pub(crate) const FOURCC_RIFF: [u8; 4] = *b"RIFF";
pub(crate) const FOURCC_WEBP: [u8; 4] = *b"WEBP";
pub(crate) const FOURCC_LOSSY: [u8; 4] = *b"VP8 ";
pub(crate) const FOURCC_LOSSLESS: [u8; 4] = *b"VP8L";
pub(crate) const FOURCC_EXTENDED: [u8; 4] = *b"VP8X";
pub(crate) const FOURCC_FRAME: [u8; 4] = *b"ANMF";
pub(crate) const FOURCC_ALPHA: [u8; 4] = *b"ALPH";
pub(crate) const FOURCC_ICC_PROFILE: [u8; 4] = *b"ICCP";
pub(crate) const FOURCC_EXIF: [u8; 4] = *b"EXIF";

pub(crate) const CHUNK_HEADER_BYTES: u64 = 8;
pub(crate) const LOSSY_MAGIC: [u8; 3] = [0x9d, 0x01, 0x2a];
pub(crate) const LOSSY_DIMENSION_MASK: u16 = 0x3fff;
pub(crate) const LOSSLESS_SIGNATURE: u8 = 0x2f;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub width: u32,
    pub height: u32,
    pub alpha: bool,
}

#[derive(Clone, Default)]
pub(crate) struct Chunks {
    pub(crate) lossy: Option<Range<u64>>,
    pub(crate) lossless: Option<Range<u64>>,
    pub(crate) alpha: Option<Range<u64>>,
    pub(crate) frame: Option<Range<u64>>,
    pub(crate) icc_profile: Option<Range<u64>>,
    pub(crate) exif: Option<Range<u64>>,
}

impl Chunks {
    const fn insert(&mut self, fourcc: [u8; 4], range: Range<u64>) {
        let slot = match fourcc {
            FOURCC_LOSSY => &mut self.lossy,
            FOURCC_LOSSLESS => &mut self.lossless,
            FOURCC_ALPHA => &mut self.alpha,
            FOURCC_FRAME => &mut self.frame,
            FOURCC_ICC_PROFILE => &mut self.icc_profile,
            FOURCC_EXIF => &mut self.exif,
            _ => return,
        };
        if slot.is_none() {
            *slot = Some(range);
        }
    }
}

pub(crate) struct Container<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) header: Header,
    pub(crate) animated: bool,
    pub(crate) chunks: Chunks,
}

pub(crate) struct ChunkHead {
    pub(crate) fourcc: [u8; 4],
    pub(crate) size: u64,
    pub(crate) size_rounded: u64,
}

pub(crate) fn read_chunk_head(cursor: &mut Cursor<'_>) -> Result<ChunkHead, WebpError> {
    let fourcc = cursor.read_array::<4>()?;
    let size = cursor.read_u32()?;
    Ok(ChunkHead {
        fourcc,
        size: u64::from(size),
        size_rounded: u64::from(size.saturating_add(size & 1)),
    })
}

pub(crate) fn parse(data: &[u8]) -> Result<Container<'_>, WebpError> {
    let mut cursor = Cursor::new(data);
    let riff = read_chunk_head(&mut cursor)?;
    if riff.fourcc != FOURCC_RIFF {
        return Err(WebpError::ChunkHeader(FOURCC_RIFF));
    }
    let sig = cursor.read_array::<4>()?;
    if sig != FOURCC_WEBP {
        return Err(WebpError::WebpSignature(sig));
    }
    let first = read_chunk_head(&mut cursor)?;
    let start = cursor.position();
    let mut chunks = Chunks::default();
    let header = match first.fourcc {
        FOURCC_LOSSY => {
            if cursor.read_u24()? & 1 != 0 {
                return Err(WebpError::NonKeyframe);
            }
            let magic = cursor.read_array::<3>()?;
            if magic != LOSSY_MAGIC {
                return Err(WebpError::LossyMagic(magic));
            }
            let (width, height) = (
                u32::from(cursor.read_u16()? & LOSSY_DIMENSION_MASK),
                u32::from(cursor.read_u16()? & LOSSY_DIMENSION_MASK),
            );
            if width == 0 || height == 0 {
                return Err(WebpError::ImageSizes);
            }
            chunks.lossy = Some(start..start + first.size);
            Header {
                width,
                height,
                alpha: false,
            }
        }
        FOURCC_LOSSLESS => {
            let sig = cursor.read_u8()?;
            if sig != LOSSLESS_SIGNATURE {
                return Err(WebpError::LosslessSignature(sig));
            }
            let bits = cursor.read_u32()?;
            if bits >> 29 != 0 {
                return Err(WebpError::LosslessVersion((bits >> 29) as u8));
            }
            chunks.lossless = Some(start..start + first.size);
            Header {
                width: (1 + bits) & 0x3fff,
                height: (1 + (bits >> 14)) & 0x3fff,
                alpha: (bits >> 28) & 1 != 0,
            }
        }
        FOURCC_EXTENDED => return parse_extended(data, cursor, riff.size, &first),
        fourcc => return Err(WebpError::ChunkHeader(fourcc)),
    };
    Ok(Container {
        data,
        header,
        animated: false,
        chunks,
    })
}

fn parse_extended<'a>(
    data: &'a [u8],
    mut cursor: Cursor<'a>,
    riff_size: u64,
    first: &ChunkHead,
) -> Result<Container<'a>, WebpError> {
    let start = cursor.position();
    let flags = cursor.read_u8()?;
    let _ = cursor.read_u24()?;
    let (width, height) = (cursor.read_u24()? + 1, cursor.read_u24()? + 1);
    if width.checked_mul(height).is_none() {
        return Err(WebpError::ImageTooLarge);
    }
    let animated = flags & 2 != 0;
    let mut chunks = Chunks::default();
    let (mut anim, mut has_xmp, mut lossy_frames) = (None, false, false);
    let mut pos = start + first.size_rounded;
    let end = pos + riff_size.saturating_sub(12);
    cursor.seek(pos);
    while pos < end {
        let Ok(head) = read_chunk_head(&mut cursor) else {
            break;
        };
        let range = pos + 8..pos + 8 + head.size;
        pos += 8 + head.size_rounded;
        match head.fourcc {
            [b'A', b'N', b'I', b'M'] if anim.is_none() => anim = Some(range),
            [b'X', b'M', b'P', b' '] => has_xmp = true,
            _ => chunks.insert(head.fourcc, range),
        }
        if head.fourcc == FOURCC_FRAME {
            if head.size < 24 {
                return Err(WebpError::ChunkSize);
            }
            cursor.seek_relative(12)?;
            let _ = cursor.read_u32()?;
            let skip = if lossy_frames {
                16
            } else {
                lossy_frames = matches!(
                    read_chunk_head(&mut cursor)?.fourcc,
                    FOURCC_LOSSY | FOURCC_ALPHA
                );
                24
            };
            cursor.seek_relative(head.size_rounded as i64 - skip)?;
        } else {
            cursor.seek_relative(head.size_rounded as i64)?;
        }
    }
    if (animated && (anim.is_none() || chunks.frame.is_none()))
        || (flags & 8 != 0 && chunks.exif.is_none())
        || (flags & 4 != 0 && !has_xmp)
        || (!animated && chunks.lossy.is_some() == chunks.lossless.is_some())
    {
        return Err(WebpError::ChunkMissing);
    }
    if animated {
        let range = anim.unwrap();
        let len = range.end - range.start;
        if len > 6 {
            return Err(WebpError::ChunkSize);
        }
        cursor.seek(range.start);
        if (cursor.read(len as usize)?.len() as u64) < 6 {
            return Err(WebpError::Truncated);
        }
    }
    if let Some(frame) = chunks.frame.clone() {
        let mut p = frame.start + 16;
        cursor.seek(p);
        for _ in 0..2 {
            let head = read_chunk_head(&mut cursor)?;
            chunks.insert(head.fourcc, p + 8..p + 8 + head.size);
            p += 8 + head.size_rounded;
            if p + 8 > frame.end {
                break;
            }
        }
    }
    Ok(Container {
        data,
        header: Header {
            width,
            height,
            alpha: flags & 16 != 0,
        },
        animated,
        chunks,
    })
}
