use std::borrow::Cow;

use nanocode_compression::checksum::crc32;
use nanocode_compression::miniz::{self, Format, Level};

use crate::Color;
use crate::filter::adaptive;

const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'];
const DATA_CHUNK_BYTES_MAX: usize = (u32::MAX >> 1) as usize;

pub enum Pixels<'a> {
    Eight(&'a [u8]),
    Sixteen(&'a [u16]),
}

pub struct Encoding<'a> {
    pub width: u32,
    pub height: u32,
    pub color: Color,
    pub pixels: Pixels<'a>,
    pub icc_profile: Option<&'a [u8]>,
    pub exif: Option<&'a [u8]>,
}

const fn color_type(color: Color) -> u8 {
    match color {
        Color::L8 | Color::L16 => 0,
        Color::Rgb8 | Color::Rgb16 => 2,
        Color::La8 | Color::La16 => 4,
        Color::Rgba8 | Color::Rgba16 => 6,
    }
}

fn write_chunk(output: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
    let length = u32::try_from(data.len()).expect("a PNG chunk holds less than 4 GiB");
    output.extend_from_slice(&length.to_be_bytes());
    output.extend_from_slice(&kind);
    output.extend_from_slice(data);
    output.extend_from_slice(&crc32(crc32(0, &kind), data).to_be_bytes());
}

pub fn encode(encoding: &Encoding<'_>) -> Vec<u8> {
    let row_bytes = encoding.width as usize * encoding.color.bytes_per_pixel();
    let rows = encoding.height as usize;
    let bytes = match encoding.pixels {
        Pixels::Eight(samples) => {
            assert_eq!(encoding.color.bytes_per_sample(), 1);
            Cow::Borrowed(samples)
        }
        Pixels::Sixteen(samples) => {
            assert_eq!(encoding.color.bytes_per_sample(), 2);
            Cow::Owned(samples.iter().flat_map(|s| s.to_be_bytes()).collect())
        }
    };
    assert_eq!(bytes.len(), row_bytes * rows);
    let mut output = Vec::with_capacity(bytes.len() / 2);
    output.extend_from_slice(&SIGNATURE);
    let mut header = [0u8; 13];
    header[..4].copy_from_slice(&encoding.width.to_be_bytes());
    header[4..8].copy_from_slice(&encoding.height.to_be_bytes());
    header[8] = 8 * encoding.color.bytes_per_sample() as u8;
    header[9] = color_type(encoding.color);
    write_chunk(&mut output, *b"IHDR", &header);
    if let Some(profile) = encoding.icc_profile {
        let compressed = miniz::compress(profile, Level::DEFAULT, Format::Zlib);
        let mut data = Vec::with_capacity(3 + compressed.len());
        data.extend_from_slice(b"_\0\0");
        data.extend_from_slice(&compressed);
        write_chunk(&mut output, *b"iCCP", &data);
    }
    if let Some(exif) = encoding.exif {
        write_chunk(&mut output, *b"eXIf", exif);
    }
    let compressed = compress_rows(&bytes, row_bytes, rows, encoding.color.bytes_per_pixel());
    for part in compressed.chunks(DATA_CHUNK_BYTES_MAX) {
        write_chunk(&mut output, *b"IDAT", part);
    }
    write_chunk(&mut output, *b"IEND", &[]);
    output
}

fn compress_rows(bytes: &[u8], row_bytes: usize, rows: usize, stride: usize) -> Vec<u8> {
    let mut writer = miniz::Writer::new(Level::FAST, Format::Zlib);
    let zeros = vec![0u8; row_bytes];
    let mut previous = zeros.as_slice();
    let mut current = vec![0u8; row_bytes + 1];
    let mut scratch = vec![0u8; row_bytes];
    for row in bytes.chunks_exact(row_bytes.max(1)).take(rows) {
        let filter = adaptive(stride, previous, row, &mut current[1..], &mut scratch);
        current[0] = filter as u8;
        writer.write(&current);
        previous = row;
    }
    writer.finish()
}
