use nanocode_image::{Decoder, Format, Image, Limits};

const MAX_DECODE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_DIMENSION: u32 = 32768;

pub fn media_type(format: Format) -> Result<Option<&'static str>, String> {
    match format {
        Format::Png => Ok(Some("image/png")),
        Format::Jpeg => Ok(Some("image/jpeg")),
        Format::Gif => Ok(Some("image/gif")),
        Format::WebP => Ok(Some("image/webp")),
        Format::Bmp | Format::Pnm => Ok(None),
        _ => Err("unsupported image format; use PNG, JPEG, GIF, WebP, BMP or PNM".into()),
    }
}

pub fn decode(bytes: &[u8], format: Format) -> Result<Image, String> {
    let limits = Limits {
        alloc_bytes_max: MAX_DECODE_BYTES,
        dimension_max: Some(MAX_DIMENSION),
    };
    Decoder::new(bytes, format, limits)
        .and_then(|mut decoder| {
            decoder.reserve()?;
            decoder.decode()
        })
        .map(|decoded| decoded.image)
        .map_err(|e| format!("invalid or oversized image: {e}"))
}
