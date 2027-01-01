use alloc::vec;
use alloc::vec::Vec;
use core::ops::Range;

use crate::alpha;
use crate::container::{
    self, CHUNK_HEADER_BYTES, FOURCC_ALPHA, FOURCC_FRAME, FOURCC_LOSSLESS, FOURCC_LOSSY, Header,
};
use crate::error::WebpError;
use crate::lossless;
use crate::lossy::{self, Expected};
use crate::stream::Cursor;
use crate::yuv;

struct Rect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    blend: bool,
}

pub(crate) fn first_frame(
    data: &[u8],
    frame: Range<u64>,
    canvas: Header,
    output: &mut [u8],
) -> Result<(), WebpError> {
    let mut cursor = Cursor::new(data);
    cursor.seek(frame.start - CHUNK_HEADER_BYTES);
    let head = container::read_chunk_head(&mut cursor)?;
    if head.fourcc != FOURCC_FRAME || head.size < 32 {
        return Err(WebpError::ChunkHeader(FOURCC_FRAME));
    }
    let rect = read_rect(&mut cursor, canvas)?;
    let (pixels, has_alpha) = decode_frame(&mut cursor, head.size, &rect)?;
    let canvas_bytes = canvas.width as usize * canvas.height as usize * 4;
    if canvas.alpha {
        composite(output, canvas, &pixels, has_alpha, &rect);
    } else {
        let mut rgba = vec![0; canvas_bytes];
        composite(&mut rgba, canvas, &pixels, has_alpha, &rect);
        alpha::strip_alpha(&rgba, output);
    }
    Ok(())
}

fn read_rect(cursor: &mut Cursor<'_>, canvas: Header) -> Result<Rect, WebpError> {
    let x = cursor.read_u24()? * 2;
    let y = cursor.read_u24()? * 2;
    let width = cursor.read_u24()? + 1;
    let height = cursor.read_u24()? + 1;
    if width > 16384 || height > 16384 {
        return Err(WebpError::ImageTooLarge);
    }
    if x + width > canvas.width || y + height > canvas.height {
        return Err(WebpError::FrameOutsideImage);
    }
    let _ = cursor.read_u24()?;
    let flags = cursor.read_u8()?;
    Ok(Rect {
        x,
        y,
        width,
        height,
        blend: flags & 2 == 0,
    })
}

fn decode_frame(
    cursor: &mut Cursor<'_>,
    frame_size: u64,
    rect: &Rect,
) -> Result<(Vec<u8>, bool), WebpError> {
    let (width, height) = (rect.width, rect.height);
    let count = width as usize * height as usize;
    let head = container::read_chunk_head(cursor)?;
    if head.size_rounded + 24 > frame_size {
        return Err(WebpError::ChunkHeader(head.fourcc));
    }
    match head.fourcc {
        FOURCC_LOSSY => {
            let img = lossy::decode(cursor.take(head.size), Expected::Size { width, height })?;
            let mut rgb = vec![0; count * 3];
            yuv::fill_fancy::<3>(&mut rgb, &img)?;
            Ok((rgb, false))
        }
        FOURCC_LOSSLESS => {
            let mut rgba = vec![0; count * 4];
            lossless::decode_explicit(cursor.take(head.size), width, height, &mut rgba)?;
            Ok((rgba, true))
        }
        FOURCC_ALPHA => {
            if head.size_rounded + 32 > frame_size {
                return Err(WebpError::ChunkHeader(head.fourcc));
            }
            let next = cursor.position() + head.size_rounded;
            let plane = alpha::read(cursor.take(head.size), width as u16, height as u16)?;
            cursor.seek(next);
            let img_head = container::read_chunk_head(cursor)?;
            if head.size + img_head.size + 32 > frame_size {
                return Err(WebpError::ChunkHeader(img_head.fourcc));
            }
            let img = lossy::decode(
                cursor.take(img_head.size),
                Expected::AreaAtMost(count as u64),
            )?;
            let mut rgba = vec![0; count * 4];
            yuv::fill_fancy::<4>(&mut rgba, &img)?;
            alpha::apply(
                &plane,
                usize::from(img.width),
                usize::from(img.height),
                &mut rgba,
            )?;
            Ok((rgba, true))
        }
        fourcc => Err(WebpError::ChunkHeader(fourcc)),
    }
}

fn composite(canvas: &mut [u8], hdr: Header, pixels: &[u8], has_alpha: bool, rect: &Rect) {
    let (cw, fw) = (hdr.width as usize, rect.width as usize);
    let w = rect.width.min(hdr.width.saturating_sub(rect.x)) as usize;
    let h = rect.height.min(hdr.height.saturating_sub(rect.y)) as usize;
    let (rx, ry) = (rect.x as usize, rect.y as usize);
    for row in 0..h {
        let dst = &mut canvas[(rx + (ry + row) * cw) * 4..][..w * 4];
        if has_alpha {
            let src = &pixels[row * fw * 4..][..w * 4];
            if rect.blend {
                for (i, o) in src
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst.as_chunks_mut::<4>().0)
                {
                    *o = blend(*i, *o);
                }
            } else {
                dst.copy_from_slice(src);
            }
        } else {
            let src = &pixels[row * fw * 3..][..w * 3];
            for (i, o) in src
                .as_chunks::<3>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<4>().0)
            {
                *o = [i[0], i[1], i[2], 255];
            }
        }
    }
}

fn blend(src: [u8; 4], dst: [u8; 4]) -> [u8; 4] {
    let sa = u32::from(src[3]);
    if sa == 0 {
        return dst;
    }
    let v = u32::from(dst[3]) * (255 - sa);
    let df = (((v + 0x80) >> 8) + v + 0x80) >> 8;
    let ba = sa + df;
    let scale = (1u32 << 24) / ba;
    let ch = |i: usize| (((u32::from(src[i]) * sa + u32::from(dst[i]) * df) * scale) >> 24) as u8;
    [ch(0), ch(1), ch(2), ba as u8]
}
