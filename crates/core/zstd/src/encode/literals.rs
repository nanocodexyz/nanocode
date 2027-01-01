use super::huffman::{Huffman, SYMBOLS};

fn finish_compressed_header(
    out: &mut [u8],
    start: usize,
    header_size: usize,
    kind: u32,
    single: bool,
    size: usize,
    compressed: usize,
) {
    let (format, shift) = match header_size {
        3 => (u64::from(!single), 14),
        4 => (2, 18),
        _ => (3, 22),
    };
    let val =
        u64::from(kind) | (format << 2) | ((size as u64) << 4) | ((compressed as u64) << shift);
    out[start..start + header_size].copy_from_slice(&val.to_le_bytes()[..header_size]);
}

fn encode_streams(
    out: &mut Vec<u8>,
    literals: &[u8],
    single: bool,
    huffman: &Huffman,
    committed: bool,
) {
    if single {
        return huffman.encode(out, literals, committed);
    }
    let jump = out.len();
    out.resize(jump + 6, 0);
    for (i, part) in literals.chunks(literals.len().div_ceil(4)).enumerate() {
        let before = out.len();
        huffman.encode(out, part, committed);
        if i < 3 {
            let len = (out.len() - before) as u16;
            out[jump + 2 * i..jump + 2 * i + 2].copy_from_slice(&len.to_le_bytes());
        }
    }
}

pub(crate) fn write(out: &mut Vec<u8>, literals: &[u8], huffman: &mut Huffman) {
    huffman.mark_pending(false);
    let size = literals.len();
    if size < 64 {
        return write_raw(out, literals);
    }
    let mut counts = [0u32; SYMBOLS];
    for &b in literals {
        counts[usize::from(b)] += 1;
    }
    let (mut max_sym, mut most) = (0usize, 0u32);
    for (i, &c) in counts.iter().enumerate() {
        if c > 0 {
            max_sym = i;
            most = most.max(c);
        }
    }
    if most as usize == size {
        write_header(out, 1, size);
        out.push(literals[0]);
        return;
    }
    if (most as usize) <= (size >> 7) + 4 {
        return write_raw(out, literals);
    }
    let single = size < 256;
    let start = out.len();
    let header_size = 3 + usize::from(size >= 1024) + usize::from(size >= 16 * 1024);
    let gain = (size >> 6) + 2;
    if let Some(repeat_bits) = huffman.committed_bits(&counts, max_sym) {
        let est = repeat_bits.div_ceil(8) as usize + if single { 1 } else { 10 };
        if if size <= 8192 {
            est + gain < size
        } else {
            est * 100 <= size * 78
        } {
            out.resize(start + header_size, 0);
            encode_streams(out, literals, single, huffman, true);
            let compressed = out.len() - start - header_size;
            if compressed + gain < size {
                return finish_compressed_header(
                    out,
                    start,
                    header_size,
                    3,
                    single,
                    size,
                    compressed,
                );
            }
            out.truncate(start);
        }
    }
    out.resize(start + header_size, 0);
    if !huffman.build_and_write(&counts, max_sym, 11, out) {
        out.truncate(start);
        return write_raw(out, literals);
    }
    encode_streams(out, literals, single, huffman, false);
    let compressed = out.len() - start - header_size;
    if compressed + gain >= size {
        out.truncate(start);
        return write_raw(out, literals);
    }
    huffman.mark_pending(true);
    finish_compressed_header(out, start, header_size, 2, single, size, compressed);
}

fn write_raw(out: &mut Vec<u8>, literals: &[u8]) {
    write_header(out, 0, literals.len());
    out.extend_from_slice(literals);
}

fn write_header(out: &mut Vec<u8>, kind: u32, size: usize) {
    let size = size as u32;
    if size < 32 {
        out.push((kind | (size << 3)) as u8);
    } else if size < 4096 {
        out.extend_from_slice(&((kind | (1 << 2) | (size << 4)) as u16).to_le_bytes());
    } else {
        out.extend_from_slice(&(kind | (3 << 2) | (size << 4)).to_le_bytes()[..3]);
    }
}
