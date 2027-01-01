#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod bitstream;
mod color;
mod decoder;
mod encoder;
mod error;
mod huffman;
mod idct;
mod marker;
mod process;
mod scan;

use alloc::vec::Vec;

pub use encoder::encode;
pub use error::{ColorSpace, ComponentPosition, JpegError, TableClass};
pub use marker::Marker;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Color {
    Luma,
    Rgb,
}

impl Color {
    #[must_use]
    pub const fn channels(self) -> usize {
        match self {
            Self::Luma => 1,
            Self::Rgb => 3,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub width: u32,
    pub height: u32,
    pub color: Color,
}

impl Header {
    #[must_use]
    pub fn pixel_bytes(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height) * self.color.channels() as u64
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub width: u32,
    pub height: u32,
    pub color: Color,
    pub pixels: Vec<u8>,
    pub icc_profile: Option<Vec<u8>>,
    pub exif: Option<Vec<u8>>,
}

pub fn header(bytes: &[u8]) -> Result<Header, JpegError> {
    let mut decoder = decoder::Decoder::new(bytes);
    decoder.parse_headers()?;
    Ok(decoder.header())
}

pub fn decode(bytes: &[u8], pixel_bytes_max: u64) -> Result<Decoded, JpegError> {
    let mut decoder = decoder::Decoder::new(bytes);
    decoder.parse_headers()?;
    let header = decoder.header();
    let pixel_bytes = header.pixel_bytes();
    let length = (pixel_bytes <= pixel_bytes_max)
        .then(|| usize::try_from(pixel_bytes).ok())
        .flatten()
        .ok_or(JpegError::PixelBytes {
            bytes: pixel_bytes,
            max: pixel_bytes_max,
        })?;
    let icc_profile = decoder.icc_profile();
    let exif = decoder.s.exif.take();
    let mut pixels = process::zeroed(&[length])?;
    decoder.decode_into(&mut pixels)?;
    Ok(Decoded {
        width: header.width,
        height: header.height,
        color: header.color,
        pixels,
        icc_profile,
        exif,
    })
}
