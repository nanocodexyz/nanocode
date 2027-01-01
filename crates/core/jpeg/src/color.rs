use crate::error::{ColorSpace, JpegError};

fn rgb_pixels(target: &mut [u8], width: usize) -> impl Iterator<Item = &mut [u8; 3]> {
    target.as_chunks_mut::<3>().0.iter_mut().take(width)
}

pub(crate) fn convert_row(
    s: &[&[i16]; 4],
    input: ColorSpace,
    output: ColorSpace,
    target: &mut [u8],
    width: usize,
    padded: usize,
) -> Result<(), JpegError> {
    if input.components() == 3 && input == output {
        if s[..3].iter().all(|c| !c.is_empty()) {
            for (i, px) in rgb_pixels(target, width).enumerate() {
                *px = [s[0][i] as u8, s[1][i] as u8, s[2][i] as u8];
            }
        }
        return Ok(());
    }
    match (input, output) {
        (ColorSpace::YCbCr | ColorSpace::Luma, ColorSpace::Luma) => {
            for (px, &v) in target.iter_mut().take(width).zip(s[0]) {
                *px = v as u8;
            }
            Ok(())
        }
        (ColorSpace::YCbCr, ColorSpace::Rgb) => ycbcr(s, width, padded, target),
        (ColorSpace::Ycck, ColorSpace::Rgb) => {
            ycbcr(s, width, padded, target)?;
            if !s[3].is_empty() {
                for (px, &k) in rgb_pixels(target, width).zip(s[3]) {
                    for ch in px {
                        *ch = blinn(255 - *ch, k as u8);
                    }
                }
            }
            Ok(())
        }
        (ColorSpace::Cmyk, ColorSpace::Rgb) => {
            if s.iter().all(|c| !c.is_empty()) {
                for (i, px) in rgb_pixels(target, width).enumerate() {
                    let k = s[3][i] as u8;
                    for (ch, plane) in px.iter_mut().zip(s) {
                        *ch = blinn(plane[i] as u8, k);
                    }
                }
            }
            Ok(())
        }
        _ => Err(JpegError::ColorConversion { input, output }),
    }
}

fn ycbcr(s: &[&[i16]; 4], width: usize, padded: usize, target: &mut [u8]) -> Result<(), JpegError> {
    if s[..3].iter().any(|c| c.is_empty()) {
        return Ok(());
    }
    if width < 16 && padded > 16 {
        return Err(JpegError::LayoutOutOfBounds);
    }
    let done =
        nanocode_sys::jpeg::ycbcr_to_rgb(&s[0][..width], &s[1][..width], &s[2][..width], target);
    for (px, i) in target[done * 3..]
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(done..width)
    {
        let (cr, cb) = (i32::from(s[2][i] - 128), i32::from(s[1][i] - 128));
        let base = i32::from(s[0][i]) * 16384 + ((1 << 13) - 1);
        *px = [
            ((base + cr * 22970) >> 14).clamp(0, 255) as u8,
            ((base + cr * -11700 + cb * -5638) >> 14).clamp(0, 255) as u8,
            ((base + cb * 29032) >> 14).clamp(0, 255) as u8,
        ];
    }
    Ok(())
}

const fn blinn(v: u8, f: u8) -> u8 {
    let p = v as i32 * f as i32 + 128;
    ((p + (p >> 8)) >> 8) as u8
}
