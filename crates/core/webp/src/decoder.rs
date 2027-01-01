use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use crate::alpha;
use crate::animation;
use crate::container::{self, Container, Header};
use crate::error::WebpError;
use crate::lossless;
use crate::lossy::{self, Expected};
use crate::stream::Cursor;
use crate::yuv;

pub struct Decoder<'a> {
    container: Container<'a>,
}

pub fn header(bytes: &[u8]) -> Result<Header, WebpError> {
    Ok(container::parse(bytes)?.header)
}

impl<'a> Decoder<'a> {
    pub fn new(bytes: &'a [u8]) -> Result<Self, WebpError> {
        Ok(Self {
            container: container::parse(bytes)?,
        })
    }

    pub const fn header(&self) -> Header {
        self.container.header
    }

    pub fn icc_profile(&self) -> Result<Option<&'a [u8]>, WebpError> {
        chunk_bytes(
            self.container.data,
            self.container.chunks.icc_profile.as_ref(),
        )
    }

    pub fn exif(&self) -> Result<Option<&'a [u8]>, WebpError> {
        chunk_bytes(self.container.data, self.container.chunks.exif.as_ref())
    }

    pub fn decode(&self, pixel_bytes_max: u64) -> Result<Vec<u8>, WebpError> {
        let Header {
            width,
            height,
            alpha,
        } = self.container.header;
        let bpp = if alpha { 4u64 } else { 3u64 };
        let bytes = u64::from(width) * u64::from(height) * bpp;
        if bytes > pixel_bytes_max {
            return Err(WebpError::PixelBytes {
                bytes,
                max: pixel_bytes_max,
            });
        }
        let mut pixels = vec![0; usize::try_from(bytes).map_err(|_| WebpError::ImageTooLarge)?];
        let chunks = &self.container.chunks;
        if self.container.animated {
            let frame = chunks.frame.clone().ok_or(WebpError::ChunkMissing)?;
            animation::first_frame(
                self.container.data,
                frame,
                self.container.header,
                &mut pixels,
            )?;
        } else if let Some(range) = chunks.lossless.clone() {
            let stream = Cursor::new(self.container.data).range(range.start, range.end);
            if alpha {
                lossless::decode_explicit(stream, width, height, &mut pixels)?;
            } else {
                let mut rgba = vec![0; pixels.len() / 3 * 4];
                lossless::decode_explicit(stream, width, height, &mut rgba)?;
                alpha::strip_alpha(&rgba, &mut pixels);
            }
        } else {
            let mut cursor = Cursor::new(self.container.data);
            let range = chunks.lossy.clone().ok_or(WebpError::ChunkMissing)?;
            let frame = lossy::decode(
                cursor.range(range.start, range.end),
                Expected::Size { width, height },
            )?;
            if !alpha {
                yuv::fill_fancy::<3>(&mut pixels, &frame)?;
            } else {
                yuv::fill_fancy::<4>(&mut pixels, &frame)?;
                let range = chunks.alpha.clone().ok_or(WebpError::ChunkMissing)?;
                let plane = alpha::read(
                    cursor.range(range.start, range.end),
                    frame.width,
                    frame.height,
                )?;
                alpha::apply(
                    &plane,
                    usize::from(frame.width),
                    usize::from(frame.height),
                    &mut pixels,
                )?;
            }
        }
        Ok(pixels)
    }
}

fn chunk_bytes<'a>(
    data: &'a [u8],
    range: Option<&Range<u64>>,
) -> Result<Option<&'a [u8]>, WebpError> {
    let Some(range) = range else {
        return Ok(None);
    };
    if range.start == range.end {
        return Ok(Some(&[]));
    }
    let start = usize::try_from(range.start).map_err(|_| WebpError::Truncated)?;
    let end = usize::try_from(range.end).map_err(|_| WebpError::Truncated)?;
    data.get(start..end).map(Some).ok_or(WebpError::Truncated)
}
