use crate::error::WebpError;
use crate::lossy::Frame;

#[inline(always)]
const fn mul_hi(v: u8, c: u32) -> i32 {
    ((v as u32 * c) >> 8) as i32
}

#[inline(always)]
const fn clip(v: i32) -> u8 {
    let s = v >> 6;
    if s < 0 {
        0
    } else if s > 255 {
        255
    } else {
        s as u8
    }
}

#[inline(always)]
const fn set_px(rgb: &mut [u8], y: u8, u: u8, v: u8) {
    let l = mul_hi(y, 19077);
    rgb[0] = clip(l + mul_hi(v, 26149) - 14234);
    rgb[1] = clip(l - mul_hi(u, 6419) - mul_hi(v, 13320) + 8708);
    rgb[2] = clip(l + mul_hi(u, 33050) - 17685);
}

#[inline(always)]
const fn fancy(m: u8, s1: u8, s2: u8, t: u8) -> u8 {
    ((9 * m as u16 + 3 * s1 as u16 + 3 * s2 as u16 + t as u16 + 8) >> 4) as u8
}

pub(crate) fn fill_fancy<const BPP: usize>(out: &mut [u8], frame: &Frame) -> Result<(), WebpError> {
    let (w, h) = (usize::from(frame.width), usize::from(frame.height));
    let (bw, cw, rb) = (frame.buffer_width(), w.div_ceil(2), w * BPP);
    let cbw = bw / 2;
    let (luma, blue, red) = (&frame.luma, &frame.chroma_blue, &frame.chroma_red);
    if w == 0 || h == 0 || w > luma.len() || rb > out.len() {
        return Err(WebpError::FramePixels);
    }
    fill_row::<BPP>(
        &mut out[..rb],
        &luma[..w],
        [&blue[..cw]; 2],
        [&red[..cw]; 2],
    )?;
    let pb = 2 * rb;
    let rest = out.len() - rb;
    let chunks = rest / pb;
    let rem = rest % pb;
    let pairs = chunks
        .min((h - 1) / 2)
        .min((blue.len() / cbw).saturating_sub(1));
    for p in 0..pairs {
        let (bt, bb) = (&blue[p * cbw..][..cw], &blue[(p + 1) * cbw..][..cw]);
        let (rt, rb_c) = (&red[p * cbw..][..cw], &red[(p + 1) * cbw..][..cw]);
        let (r0, r1) = out[rb + p * pb..][..pb].split_at_mut(rb);
        fill_row::<BPP>(r0, &luma[bw * (1 + 2 * p)..][..w], [bt, bb], [rt, rb_c])?;
        fill_row::<BPP>(r1, &luma[bw * (2 + 2 * p)..][..w], [bb, bt], [rb_c, rt])?;
    }
    if rem == 0 {
        return Ok(());
    }
    if (h - 1).is_multiple_of(2) {
        return Err(WebpError::FramePixels);
    }
    let cs = (h.div_ceil(2) - 1) * cbw;
    fill_row::<BPP>(
        &mut out[rb + chunks * pb..][..rem],
        &luma[bw * (h - 1)..][..w],
        [&blue[cs..][..cw]; 2],
        [&red[cs..][..cw]; 2],
    )
}

fn fill_row<const BPP: usize>(
    row: &mut [u8],
    luma: &[u8],
    [bn, bf]: [&[u8]; 2],
    [rn, rf]: [&[u8]; 2],
) -> Result<(), WebpError> {
    if row.len() < BPP {
        return Err(WebpError::FramePixels);
    }
    set_px(
        &mut row[..3],
        luma[0],
        fancy(bn[0], bn[0], bf[0], bf[0]),
        fancy(rn[0], rn[0], rf[0], rf[0]),
    );
    let rest = row.len() - BPP;
    let chunks = rest / (2 * BPP);
    let pairs = chunks.min((luma.len() - 1) / 2).min(bn.len() - 1);
    for (p, dst) in row[BPP..].chunks_exact_mut(2 * BPP).take(pairs).enumerate() {
        set_px(
            &mut dst[..3],
            luma[1 + 2 * p],
            fancy(bn[p], bn[p + 1], bf[p], bf[p + 1]),
            fancy(rn[p], rn[p + 1], rf[p], rf[p + 1]),
        );
        set_px(
            &mut dst[BPP..BPP + 3],
            luma[2 + 2 * p],
            fancy(bn[p + 1], bn[p], bf[p + 1], bf[p]),
            fancy(rn[p + 1], rn[p], rf[p + 1], rf[p]),
        );
    }
    if (luma.len() - 1) % 2 == 1 {
        if rest % (2 * BPP) < 3 {
            return Err(WebpError::FramePixels);
        }
        let (s, last) = (BPP + chunks * 2 * BPP, bn.len() - 1);
        set_px(
            &mut row[s..s + 3],
            luma[luma.len() - 1],
            fancy(bn[last], bn[last], bf[last], bf[last]),
            fancy(rn[last], rn[last], rf[last], rf[last]),
        );
    }
    Ok(())
}
