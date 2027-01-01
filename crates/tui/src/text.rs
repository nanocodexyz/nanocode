use std::ops::Range;

const BLOCK_BYTES: usize = 32;

fn first(b: &[u8], cand: impl Fn(u8) -> bool, pred: impl Fn(usize) -> bool) -> usize {
    let mut off = 0;
    for blk in b.as_chunks::<BLOCK_BYTES>().0 {
        if blk.iter().fold(false, |any, &x| any | cand(x))
            && let Some(i) = (off..off + BLOCK_BYTES).find(|&i| pred(i))
        {
            return i;
        }
        off += BLOCK_BYTES;
    }
    (off..b.len()).find(|&i| pred(i)).unwrap_or(b.len())
}

pub(crate) fn ascii_prefix(text: &str, nl: bool) -> usize {
    let b = text.as_bytes();
    first(
        b,
        |c| !(b' '..=b'~').contains(&c),
        |i| !(b' '..=b'~').contains(&b[i]) && !(nl && b[i] == b'\n'),
    )
}

pub(crate) fn control_prefix(text: &str, nl: bool) -> usize {
    let b = text.as_bytes();
    first(
        b,
        |c| (c < b' ') | (c == 0x7f) | (c == 0xc2),
        |i| {
            (b[i] < b' ' || b[i] == 0x7f) && !(nl && b[i] == b'\n')
                || (b[i] == 0xc2 && b[i + 1] < 0xa0)
        },
    )
}

pub(crate) fn ascii_rows(
    text: &str,
    width: usize,
    prefer_words: bool,
    preserve_ws: bool,
) -> Vec<(Range<usize>, usize, usize)> {
    let b = text.as_bytes();
    let (mut rows, mut ls) = (Vec::new(), 0);
    for (line, le) in memchr::memchr_iter(b'\n', b)
        .chain(Some(b.len()))
        .enumerate()
    {
        if ls == le {
            rows.push((ls..le, line, le));
        }
        let mut s = ls;
        while s < le {
            s += if preserve_ws {
                usize::from(s > ls && b[s] == b' ')
            } else {
                b[s..le].iter().take_while(|&&c| c == b' ').count()
            };
            if s == le {
                break;
            }
            let e = s.saturating_add(width).min(le);
            let min = s + if preserve_ws {
                b[s..le].iter().position(|&c| c != b' ').unwrap_or(0)
            } else {
                0
            };
            let split = if prefer_words && e < le {
                memchr::memrchr(b' ', &b[s..e])
                    .map(|o| s + o)
                    .filter(|&i| i > min)
                    .unwrap_or(e)
            } else {
                e
            };
            let ren = if preserve_ws {
                split
            } else {
                s + b[s..split].trim_ascii_end().len()
            };
            rows.push((s..ren, line, e));
            s = split;
        }
        ls = le + 1;
    }
    rows
}
