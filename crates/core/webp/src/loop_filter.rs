use crate::lossy::Frame;

type Lanes = [u8; 16];

#[derive(Clone, Copy)]
enum Mode {
    Simple(u8),
    Subblock { edge: u8, interior: u8, hev: u8 },
    Macroblock { edge: u8, interior: u8, hev: u8 },
}

#[inline(always)]
const fn s8(v: u8) -> i8 {
    (v ^ 0x80) as i8
}

#[inline(always)]
const fn sel(cond: bool, new: i8, old: u8) -> u8 {
    if cond { (new as u8) ^ 0x80 } else { old }
}

#[inline(always)]
const fn edge_ok(edge: u8, p1: u8, p0: u8, q0: u8, q1: u8) -> bool {
    let near = p0.abs_diff(q0);
    near.saturating_add(near)
        .saturating_add(p1.abs_diff(q1) >> 1)
        <= edge
}

#[inline(always)]
const fn base_adj(outer: i8, p0: i8, q0: i8) -> i8 {
    let d = q0.saturating_sub(p0);
    outer.saturating_add(d).saturating_add(d).saturating_add(d)
}

#[inline(always)]
const fn common_adj(base: i8, p0: i8, q0: i8) -> (i8, i8, i8) {
    let (low, high) = (base.saturating_add(3) >> 3, base.saturating_add(4) >> 3);
    (p0.saturating_add(low), q0.saturating_sub(high), high)
}

#[inline(always)]
const fn wide_adj(tap: i16, w: i8) -> i8 {
    ((tap * w as i16 + 63) >> 7) as i8
}

fn filter_lanes(mode: Mode, r: &mut [Lanes; 8]) {
    for i in 0..16 {
        let (sp1, sp0, sq0, sq1) = (s8(r[2][i]), s8(r[3][i]), s8(r[4][i]), s8(r[5][i]));
        let (edge, interior, hev_t, is_mb) = match mode {
            Mode::Simple(edge) => {
                let ok = edge_ok(edge, r[2][i], r[3][i], r[4][i], r[5][i]);
                let (np0, nq0, _) =
                    common_adj(base_adj(sp1.saturating_sub(sq1), sp0, sq0), sp0, sq0);
                r[3][i] = sel(ok, np0, r[3][i]);
                r[4][i] = sel(ok, nq0, r[4][i]);
                continue;
            }
            Mode::Subblock {
                edge,
                interior,
                hev,
            } => (edge, interior, hev, false),
            Mode::Macroblock {
                edge,
                interior,
                hev,
            } => (edge, interior, hev, true),
        };
        let max_in = [0, 1, 2, 4, 5, 6]
            .into_iter()
            .fold(0u8, |m, k| m.max(r[k][i].abs_diff(r[k + 1][i])));
        let ok = edge_ok(edge, r[2][i], r[3][i], r[4][i], r[5][i]) & (max_in <= interior);
        let hev = (r[2][i].abs_diff(r[3][i]) > hev_t) | (r[5][i].abs_diff(r[4][i]) > hev_t);
        if !is_mb {
            let outer = if hev { sp1.saturating_sub(sq1) } else { 0 };
            let (np0, nq0, high) = common_adj(base_adj(outer, sp0, sq0), sp0, sq0);
            let adj = if hev { 0 } else { (high + 1) >> 1 };
            r[2][i] = sel(ok, sp1.saturating_add(adj), r[2][i]);
            r[3][i] = sel(ok, np0, r[3][i]);
            r[4][i] = sel(ok, nq0, r[4][i]);
            r[5][i] = sel(ok, sq1.saturating_sub(adj), r[5][i]);
        } else {
            let (sp2, sq2) = (s8(r[1][i]), s8(r[6][i]));
            let w = base_adj(sp1.saturating_sub(sq1), sp0, sq0);
            let (np0, nq0, d1, d2) = if hev {
                let (a, b, _) = common_adj(w, sp0, sq0);
                (a, b, 0, 0)
            } else {
                let d0 = wide_adj(27, w);
                (
                    sp0.saturating_add(d0),
                    sq0.saturating_sub(d0),
                    wide_adj(18, w),
                    wide_adj(9, w),
                )
            };
            r[1][i] = sel(ok, sp2.saturating_add(d2), r[1][i]);
            r[2][i] = sel(ok, sp1.saturating_add(d1), r[2][i]);
            r[3][i] = sel(ok, np0, r[3][i]);
            r[4][i] = sel(ok, nq0, r[4][i]);
            r[5][i] = sel(ok, sq1.saturating_sub(d1), r[5][i]);
            r[6][i] = sel(ok, sq2.saturating_sub(d2), r[6][i]);
        }
    }
}

fn apply_edge(
    a: &mut [u8],
    mut b: Option<&mut [u8]>,
    pt: usize,
    stride: usize,
    vert: bool,
    mode: Mode,
) {
    if vert {
        let s = pt - 4;
        let (top, bot) = match b {
            Some(b) => (&mut a[s..], &mut b[s..]),
            None => a[s..].split_at_mut(8 * stride),
        };
        let mut rows = nanocode_sys::webp::gather_columns(top, bot, stride).unwrap_or_else(|| {
            let mut rows = [[0; 16]; 8];
            for lane in 0..16 {
                let (p, r) = if lane < 8 {
                    (&*top, lane)
                } else {
                    (&*bot, lane - 8)
                };
                for (dst, &px) in rows.iter_mut().zip(&p[r * stride..][..8]) {
                    dst[lane] = px;
                }
            }
            rows
        });
        filter_lanes(mode, &mut rows);
        if !nanocode_sys::webp::scatter_columns(top, bot, stride, &rows) {
            for lane in 0..16 {
                let (p, r) = if lane < 8 {
                    (&mut *top, lane)
                } else {
                    (&mut *bot, lane - 8)
                };
                for (px, src) in p[r * stride..][..8].iter_mut().zip(&rows) {
                    *px = src[lane];
                }
            }
        }
        return;
    }
    let s = pt - 4 * stride;
    let changed = match mode {
        Mode::Simple(_) => 3..5,
        Mode::Subblock { .. } => 2..6,
        Mode::Macroblock { .. } => 1..7,
    };
    let mut rows = [[0; 16]; 8];
    for (r, dst) in rows.iter_mut().enumerate() {
        match b.as_deref() {
            None => dst.copy_from_slice(&a[s + r * stride..][..16]),
            Some(b) => {
                dst[..8].copy_from_slice(&a[s + r * stride..][..8]);
                dst[8..].copy_from_slice(&b[s + r * stride..][..8]);
            }
        }
    }
    filter_lanes(mode, &mut rows);
    for r in changed {
        match b.as_deref_mut() {
            None => a[s + r * stride..][..16].copy_from_slice(&rows[r]),
            Some(b) => {
                a[s + r * stride..][..8].copy_from_slice(&rows[r][..8]);
                b[s + r * stride..][..8].copy_from_slice(&rows[r][8..]);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn filter_macroblock(
    frame: &mut Frame,
    mb_w: usize,
    row: usize,
    col: usize,
    simple: bool,
    level: u8,
    interior: u8,
    hev: u8,
    inner: bool,
) {
    let (ls, cs) = (mb_w * 16, mb_w * 8);
    let (l0, c0) = (row * 16 * ls + col * 16, row * 8 * cs + col * 8);
    let (mb_edge, sub_edge) = ((level + 2) * 2 + interior, level * 2 + interior);
    let (outer_m, inner_m) = if simple {
        (Mode::Simple(mb_edge), Mode::Simple(sub_edge))
    } else {
        (
            Mode::Macroblock {
                edge: mb_edge,
                interior,
                hev,
            },
            Mode::Subblock {
                edge: sub_edge,
                interior,
                hev,
            },
        )
    };
    for (vert, has_outer, l_step, c_step) in [(true, col > 0, 1, 1), (false, row > 0, ls, cs)] {
        if has_outer {
            apply_edge(&mut frame.luma, None, l0, ls, vert, outer_m);
            if !simple {
                apply_edge(
                    &mut frame.chroma_blue,
                    Some(&mut frame.chroma_red),
                    c0,
                    cs,
                    vert,
                    outer_m,
                );
            }
        }
        if inner {
            for d in [4, 8, 12] {
                apply_edge(&mut frame.luma, None, l0 + d * l_step, ls, vert, inner_m);
            }
            if !simple {
                apply_edge(
                    &mut frame.chroma_blue,
                    Some(&mut frame.chroma_red),
                    c0 + 4 * c_step,
                    cs,
                    vert,
                    inner_m,
                );
            }
        }
    }
}
