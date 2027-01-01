use alloc::vec::Vec;

use super::Strategy;

pub(super) const STD_MIN_MATCH: usize = 3;
pub(super) const STD_MAX_MATCH: usize = 258;
pub(super) const LENGTH_CODES: usize = 29;
pub(super) const LITERALS: usize = 256;
pub(super) const END_BLOCK: usize = 256;
pub(super) const LITERAL_CODES: usize = LITERALS + 1 + LENGTH_CODES;
pub(super) const DISTANCE_CODES: usize = 30;
pub(super) const BIT_LENGTH_CODES: usize = 19;
pub(super) const HEAP_SIZE: usize = 2 * LITERAL_CODES + 1;
const MAX_BITS: usize = 15;

const EXTRA_LENGTH_BITS: [u8; LENGTH_CODES] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const EXTRA_DISTANCE_BITS: [u8; DISTANCE_CODES] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const EXTRA_BL_BITS: [u8; BIT_LENGTH_CODES] =
    [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 3, 7];
const BL_ORDER: [u8; BIT_LENGTH_CODES] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

#[derive(Clone, Copy, Default)]
pub(super) struct Node {
    pub(super) fc: u16,
    pub(super) dl: u16,
}

const fn canonical_tree<const N: usize>(lengths: [u16; N]) -> [Node; N] {
    let mut counts = [0u16; MAX_BITS + 1];
    let mut i = 0;
    while i < N {
        counts[lengths[i] as usize] += 1;
        i += 1;
    }
    let mut next_code = [0u16; MAX_BITS + 1];
    let mut code = 0u16;
    let mut bits = 1;
    while bits <= MAX_BITS {
        code = (code + counts[bits - 1]) << 1;
        next_code[bits] = code;
        bits += 1;
    }
    let mut tree = [Node { fc: 0, dl: 0 }; N];
    let mut i = 0;
    while i < N {
        let len = lengths[i];
        tree[i] = Node {
            fc: next_code[len as usize].reverse_bits() >> (16 - len),
            dl: len,
        };
        next_code[len as usize] += 1;
        i += 1;
    }
    tree
}

const STATIC_LITERAL_TREE: [Node; LITERAL_CODES + 2] = {
    let mut lengths = [0u16; LITERAL_CODES + 2];
    let mut i = 0;
    while i < LITERAL_CODES + 2 {
        lengths[i] = if i < 144 {
            8
        } else if i < 256 {
            9
        } else if i < 280 {
            7
        } else {
            8
        };
        i += 1;
    }
    canonical_tree(lengths)
};

const STATIC_DISTANCE_TREE: [Node; DISTANCE_CODES] = canonical_tree([5; DISTANCE_CODES]);

struct CodeTables {
    length_code: [u8; 256],
    base_length: [u8; LENGTH_CODES],
    distance_code: [u8; 512],
    base_distance: [u16; DISTANCE_CODES],
}

const CODE_TABLES: CodeTables = {
    let mut t = CodeTables {
        length_code: [0; 256],
        base_length: [0; LENGTH_CODES],
        distance_code: [0; 512],
        base_distance: [0; DISTANCE_CODES],
    };
    let mut len = 0;
    let mut code = 0;
    while code < LENGTH_CODES - 1 {
        t.base_length[code] = len as u8;
        let mut n = 0;
        while n < (1 << EXTRA_LENGTH_BITS[code]) {
            t.length_code[len] = code as u8;
            len += 1;
            n += 1;
        }
        code += 1;
    }
    t.length_code[len - 1] = code as u8;
    let mut dist = 0;
    let mut code = 0;
    while code < 16 {
        t.base_distance[code] = dist as u16;
        let mut n = 0;
        while n < (1 << EXTRA_DISTANCE_BITS[code]) {
            t.distance_code[dist] = code as u8;
            dist += 1;
            n += 1;
        }
        code += 1;
    }
    dist >>= 7;
    while code < DISTANCE_CODES {
        t.base_distance[code] = (dist << 7) as u16;
        let mut n = 0;
        while n < (1 << (EXTRA_DISTANCE_BITS[code] - 7)) {
            t.distance_code[256 + dist] = code as u8;
            dist += 1;
            n += 1;
        }
        code += 1;
    }
    t
};

#[inline]
pub(super) fn length_code(length: u8) -> usize {
    usize::from(CODE_TABLES.length_code[usize::from(length)])
}

#[inline]
pub(super) fn distance_code(distance: usize) -> usize {
    let idx = if distance < 256 {
        distance
    } else {
        256 + (distance >> 7)
    };
    usize::from(CODE_TABLES.distance_code[idx])
}

#[derive(Clone)]
pub(super) struct BitWriter {
    pub(super) buf: Vec<u8>,
    pub(super) pos: usize,
    hold: u64,
    pub(super) bits_valid: u8,
}

impl BitWriter {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
            pos: 0,
            hold: 0,
            bits_valid: 0,
        }
    }

    pub(super) fn clear(&mut self) {
        self.buf.clear();
        self.pos = 0;
        self.hold = 0;
        self.bits_valid = 0;
    }

    pub(super) fn pending_len(&self) -> usize {
        self.buf.len() - self.pos
    }

    pub(super) fn pending_bytes(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    pub(super) fn advance(&mut self, count: usize) {
        self.pos += count;
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        }
    }

    pub(super) fn extend(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub(super) fn flush_bits(&mut self) {
        let bytes = self.bits_valid / 8;
        if bytes > 0 {
            self.buf
                .extend_from_slice(&self.hold.to_le_bytes()[..usize::from(bytes)]);
            let shift = u32::from(bytes) * 8;
            self.hold = self.hold.checked_shr(shift).unwrap_or(0);
            self.bits_valid -= bytes * 8;
        }
    }

    pub(super) fn emit_align(&mut self) {
        let bytes = self.bits_valid.div_ceil(8);
        if bytes > 0 {
            self.buf
                .extend_from_slice(&self.hold.to_le_bytes()[..usize::from(bytes)]);
            self.hold = 0;
            self.bits_valid = 0;
        }
    }

    #[inline]
    pub(super) fn send_bits(&mut self, value: u64, length: u8) {
        let total = self.bits_valid + length;
        self.hold |= value << self.bits_valid;
        if total < 64 {
            self.bits_valid = total;
        } else {
            self.buf.extend_from_slice(&self.hold.to_le_bytes());
            self.hold = value >> (64 - self.bits_valid);
            self.bits_valid = total - 64;
        }
    }

    #[inline]
    fn send_code(&mut self, code: usize, tree: &[Node]) {
        let node = tree[code];
        self.send_bits(u64::from(node.fc), node.dl as u8);
    }

    pub(super) fn emit_header(&mut self, block_type: u64, last: bool) {
        self.send_bits((block_type << 1) | u64::from(last), 3);
    }

    pub(super) fn align_empty_static(&mut self) {
        self.emit_header(1, false);
        self.send_code(END_BLOCK, &STATIC_LITERAL_TREE);
        self.flush_bits();
    }

    pub(super) fn stored_block(&mut self, data: &[u8], last: bool) {
        self.emit_header(0, last);
        self.emit_align();
        let len = data.len() as u16;
        self.buf.extend_from_slice(&len.to_le_bytes());
        self.buf.extend_from_slice(&(!len).to_le_bytes());
        self.buf.extend_from_slice(data);
    }

    fn compress_block(&mut self, symbols: &[(u16, u8)], ltree: &[Node], dtree: &[Node]) {
        for &(dist, val) in symbols {
            if dist == 0 {
                self.send_code(usize::from(val), ltree);
            } else {
                let lc = length_code(val);
                let ln = ltree[lc + LITERALS + 1];
                let mut bits = u64::from(ln.fc);
                let mut blen = ln.dl as u8;
                let lextra = EXTRA_LENGTH_BITS[lc];
                if lextra != 0 {
                    bits |= u64::from(val - CODE_TABLES.base_length[lc]) << blen;
                    blen += lextra;
                }
                let d = dist - 1;
                let dc = distance_code(usize::from(d));
                let dn = dtree[dc];
                bits |= u64::from(dn.fc) << blen;
                blen += dn.dl as u8;
                let dextra = EXTRA_DISTANCE_BITS[dc];
                if dextra != 0 {
                    bits |= u64::from(d - CODE_TABLES.base_distance[dc]) << blen;
                    blen += dextra;
                }
                self.send_bits(bits, blen);
            }
        }
        self.send_code(END_BLOCK, ltree);
    }
}

struct TreeSpec {
    static_tree: &'static [Node],
    extra_bits: &'static [u8],
    extra_base: usize,
    elems: usize,
    max_length: u16,
}

const LITERAL_SPEC: TreeSpec = TreeSpec {
    static_tree: &STATIC_LITERAL_TREE,
    extra_bits: &EXTRA_LENGTH_BITS,
    extra_base: LITERALS + 1,
    elems: LITERAL_CODES,
    max_length: MAX_BITS as u16,
};
const DISTANCE_SPEC: TreeSpec = TreeSpec {
    static_tree: &STATIC_DISTANCE_TREE,
    extra_bits: &EXTRA_DISTANCE_BITS,
    extra_base: 0,
    elems: DISTANCE_CODES,
    max_length: MAX_BITS as u16,
};
const BL_SPEC: TreeSpec = TreeSpec {
    static_tree: &[],
    extra_bits: &EXTRA_BL_BITS,
    extra_base: 0,
    elems: BIT_LENGTH_CODES,
    max_length: 7,
};

fn build_tree(
    tree: &mut [Node],
    spec: &TreeSpec,
    opt_bits: &mut usize,
    static_bits: &mut usize,
) -> usize {
    let mut heap = [0u32; HEAP_SIZE];
    let mut depth = [0u8; HEAP_SIZE];
    let mut heap_len = 0usize;
    let mut max_code: isize = -1;
    for (n, node) in tree[..spec.elems].iter_mut().enumerate() {
        if node.fc > 0 {
            heap_len += 1;
            heap[heap_len] = n as u32;
            max_code = n as isize;
            depth[n] = 0;
        } else {
            node.dl = 0;
        }
    }
    while heap_len < 2 {
        heap_len += 1;
        let node = if max_code < 2 {
            max_code += 1;
            max_code as usize
        } else {
            0
        };
        heap[heap_len] = node as u32;
        tree[node].fc = 1;
        depth[node] = 0;
        *opt_bits -= 1;
        if !spec.static_tree.is_empty() {
            *static_bits -= usize::from(spec.static_tree[node].dl);
        }
    }
    let max_code = max_code as usize;

    let key = |tree: &[Node], depth: &[u8], idx: u32| -> u32 {
        (u32::from(tree[idx as usize].fc) << 8) | u32::from(depth[idx as usize])
    };
    let sift_down =
        |heap: &mut [u32], heap_len: usize, tree: &[Node], depth: &[u8], mut k: usize| {
            let v = heap[k];
            let vk = key(tree, depth, v);
            let mut j = k << 1;
            while j <= heap_len {
                let mut jk = key(tree, depth, heap[j]);
                if j < heap_len {
                    let sk = key(tree, depth, heap[j + 1]);
                    if sk <= jk {
                        j += 1;
                        jk = sk;
                    }
                }
                if vk <= jk {
                    break;
                }
                heap[k] = heap[j];
                k = j;
                j <<= 1;
            }
            heap[k] = v;
        };

    for n in (1..=heap_len / 2).rev() {
        sift_down(&mut heap, heap_len, tree, &depth, n);
    }

    let mut heap_max = HEAP_SIZE;
    let mut next_node = spec.elems;
    while heap_len >= 2 {
        let n = heap[1] as usize;
        heap[1] = heap[heap_len];
        heap_len -= 1;
        sift_down(&mut heap, heap_len, tree, &depth, 1);
        let m = heap[1] as usize;
        heap_max -= 1;
        heap[heap_max] = n as u32;
        heap_max -= 1;
        heap[heap_max] = m as u32;
        tree[next_node].fc = tree[n].fc + tree[m].fc;
        depth[next_node] = depth[n].max(depth[m]) + 1;
        tree[n].dl = next_node as u16;
        tree[m].dl = next_node as u16;
        heap[1] = next_node as u32;
        next_node += 1;
        sift_down(&mut heap, heap_len, tree, &depth, 1);
    }
    heap_max -= 1;
    heap[heap_max] = heap[1];

    let mut bl_count = [0u16; MAX_BITS + 1];
    tree[heap[heap_max] as usize].dl = 0;
    let mut overflow = 0i32;
    for &idx in &heap[heap_max + 1..HEAP_SIZE] {
        let n = idx as usize;
        let mut bits = tree[usize::from(tree[n].dl)].dl + 1;
        if bits > spec.max_length {
            bits = spec.max_length;
            overflow += 1;
        }
        tree[n].dl = bits;
        if n > max_code {
            continue;
        }
        bl_count[usize::from(bits)] += 1;
        let extra = if n >= spec.extra_base {
            usize::from(spec.extra_bits[n - spec.extra_base])
        } else {
            0
        };
        let freq = usize::from(tree[n].fc);
        *opt_bits += freq * (usize::from(bits) + extra);
        if !spec.static_tree.is_empty() {
            *static_bits += freq * (usize::from(spec.static_tree[n].dl) + extra);
        }
    }
    if overflow > 0 {
        let max_len = usize::from(spec.max_length);
        while overflow > 0 {
            let mut bits = max_len - 1;
            while bl_count[bits] == 0 {
                bits -= 1;
            }
            bl_count[bits] -= 1;
            bl_count[bits + 1] += 2;
            bl_count[max_len] -= 1;
            overflow -= 2;
        }
        let mut h = HEAP_SIZE;
        for bits in (1..=spec.max_length).rev() {
            let mut n = bl_count[usize::from(bits)];
            while n != 0 {
                h -= 1;
                let m = heap[h] as usize;
                if m > max_code {
                    continue;
                }
                if tree[m].dl != bits {
                    let freq = usize::from(tree[m].fc);
                    *opt_bits =
                        *opt_bits + usize::from(bits) * freq - usize::from(tree[m].dl) * freq;
                    tree[m].dl = bits;
                }
                n -= 1;
            }
        }
    }

    let mut next_code = [0u16; MAX_BITS + 1];
    let mut code = 0u16;
    for bits in 1..=MAX_BITS {
        code = (code + bl_count[bits - 1]) << 1;
        next_code[bits] = code;
    }
    for node in &mut tree[..=max_code] {
        let len = node.dl;
        if len != 0 {
            node.fc = next_code[usize::from(len)].reverse_bits() >> (16 - len);
            next_code[usize::from(len)] += 1;
        }
    }
    max_code
}

fn visit_rle(tree: &[Node], max_code: usize, mut emit: impl FnMut(usize, u64, u8)) {
    let mut prev = u16::MAX;
    let mut next = tree[0].dl;
    let mut count = 0u16;
    let limits = |next_len: u16, cur: u16| -> (u16, u16) {
        if next_len == 0 {
            (138, 3)
        } else if cur == next_len {
            (6, 3)
        } else {
            (7, 4)
        }
    };
    let (mut max_count, mut min_count) = limits(next, u16::MAX);
    for n in 0..=max_code {
        let cur = next;
        next = if n < max_code {
            tree[n + 1].dl
        } else {
            u16::MAX
        };
        count += 1;
        if count < max_count && cur == next {
            continue;
        }
        if count < min_count {
            for _ in 0..count {
                emit(usize::from(cur), 0, 0);
            }
        } else if cur != 0 {
            if cur != prev {
                emit(usize::from(cur), 0, 0);
                count -= 1;
            }
            emit(16, u64::from(count - 3), 2);
        } else if count <= 10 {
            emit(17, u64::from(count - 3), 3);
        } else {
            emit(18, u64::from(count - 11), 7);
        }
        count = 0;
        prev = cur;
        (max_count, min_count) = limits(next, cur);
    }
}

pub(super) fn flush_block(
    bits: &mut BitWriter,
    symbols: &[(u16, u8)],
    ltree: &mut [Node; HEAP_SIZE],
    dtree: &mut [Node; 2 * DISTANCE_CODES + 1],
    stored: Option<&[u8]>,
    stored_len: usize,
    level: u8,
    strategy: Strategy,
    last: bool,
) {
    let mut opt_bits = 0usize;
    let mut static_bits = 0usize;
    let mut bl_tree = [Node::default(); 2 * BIT_LENGTH_CODES + 1];
    let (mut lmax, mut dmax, mut bl_max) = (0, 0, 0);
    let (mut opt_bytes, static_bytes);

    if symbols.is_empty() {
        opt_bytes = 0;
        static_bytes = 0;
    } else if level > 0 {
        lmax = build_tree(ltree, &LITERAL_SPEC, &mut opt_bits, &mut static_bits);
        dmax = build_tree(dtree, &DISTANCE_SPEC, &mut opt_bits, &mut static_bits);
        visit_rle(ltree, lmax, |sym, _, _| bl_tree[sym].fc += 1);
        visit_rle(dtree, dmax, |sym, _, _| bl_tree[sym].fc += 1);
        build_tree(&mut bl_tree, &BL_SPEC, &mut opt_bits, &mut static_bits);
        bl_max = BIT_LENGTH_CODES - 1;
        while bl_max >= 3 && bl_tree[usize::from(BL_ORDER[bl_max])].dl == 0 {
            bl_max -= 1;
        }
        opt_bits += 3 * (bl_max + 1) + 5 + 5 + 4;
        opt_bytes = (opt_bits + 3 + 7) / 8;
        static_bytes = (static_bits + 3 + 7) / 8;
        if static_bytes <= opt_bytes || strategy == Strategy::Fixed {
            opt_bytes = static_bytes;
        }
    } else {
        opt_bytes = stored_len + 5;
        static_bytes = stored_len + 5;
    }

    if stored_len + 4 <= opt_bytes
        && let Some(raw) = stored
    {
        bits.stored_block(raw, last);
    } else if static_bytes == opt_bytes {
        bits.emit_header(1, last);
        bits.compress_block(symbols, &STATIC_LITERAL_TREE, &STATIC_DISTANCE_TREE);
    } else {
        bits.emit_header(2, last);
        bits.send_bits((lmax + 1 - 257) as u64, 5);
        bits.send_bits((dmax + 1 - 1) as u64, 5);
        bits.send_bits((bl_max + 1 - 4) as u64, 4);
        for &code in &BL_ORDER[..=bl_max] {
            bits.send_bits(u64::from(bl_tree[usize::from(code)].dl), 3);
        }
        visit_rle(ltree, lmax, |sym, extra, eb| {
            bits.send_code(sym, &bl_tree);
            if eb != 0 {
                bits.send_bits(extra, eb);
            }
        });
        visit_rle(dtree, dmax, |sym, extra, eb| {
            bits.send_code(sym, &bl_tree);
            if eb != 0 {
                bits.send_bits(extra, eb);
            }
        });
        bits.compress_block(symbols, ltree, dtree);
    }

    if last {
        bits.emit_align();
    }
}
