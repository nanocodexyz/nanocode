use alloc::vec;
use alloc::vec::Vec;

use crate::error::WebpError;
use crate::lossless;

pub(crate) struct AlphaPlane {
    filtering: u8,
    values: Vec<u8>,
}

pub(crate) fn read(stream: &[u8], width: u16, height: u16) -> Result<AlphaPlane, WebpError> {
    let (&info, rest) = stream.split_first().ok_or(WebpError::Truncated)?;
    if (info >> 4) & 3 > 1 {
        return Err(WebpError::AlphaPreprocessing);
    }
    let count = usize::from(width) * usize::from(height);
    let values = match info & 3 {
        0 => rest.get(..count).ok_or(WebpError::Truncated)?.to_vec(),
        1 => {
            let mut rgba = vec![0; count * 4];
            lossless::decode_implicit(rest, width, height, &mut rgba)?;
            rgba.as_chunks::<4>().0.iter().map(|p| p[1]).collect()
        }
        _ => return Err(WebpError::AlphaCompression),
    };
    Ok(AlphaPlane {
        filtering: (info >> 2) & 3,
        values,
    })
}

pub(crate) fn apply(
    plane: &AlphaPlane,
    width: usize,
    height: usize,
    rgba: &mut [u8],
) -> Result<(), WebpError> {
    let count = width * height;
    if count > plane.values.len() || count * 4 > rgba.len() {
        return Err(WebpError::FramePixels);
    }
    let row_bytes = width * 4;
    let alpha = &mut rgba[..count * 4];
    if plane.filtering == 0 {
        for (dst, &v) in alpha
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(&plane.values[..count])
        {
            dst[3] = v;
        }
        return Ok(());
    }
    for (i, &v) in plane.values[..count].iter().enumerate() {
        let pos = i * 4 + 3;
        let pred = match (i % width, i < width, plane.filtering) {
            (0, true, _) => 0,
            (_, true, _) | (_, false, 1) => alpha[pos - 4],
            (_, false, 3) if i % width != 0 => (i16::from(alpha[pos - 4])
                + i16::from(alpha[pos - row_bytes])
                - i16::from(alpha[pos - row_bytes - 4]))
            .clamp(0, 255) as u8,
            _ => alpha[pos - row_bytes],
        };
        alpha[pos] = pred.wrapping_add(v);
    }
    Ok(())
}

pub(crate) fn strip_alpha(rgba: &[u8], rgb: &mut [u8]) {
    for (dst, src) in rgb
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(rgba.as_chunks::<4>().0)
    {
        dst.copy_from_slice(&src[..3]);
    }
}
