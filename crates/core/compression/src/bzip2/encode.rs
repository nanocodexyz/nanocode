use alloc::collections::BinaryHeap;
use alloc::vec::Vec;
use core::cmp::Reverse;

use super::{ALPHABET_SIZE_MAX, BYTE_VALUES, GROUP_SYMBOLS, GROUPS_MAX, RUN_A, RUN_B};

const CODE_LENGTH_ENCODE_MAX: usize = 17;
const NODE_SLOTS: usize = ALPHABET_SIZE_MAX * 2;
const GROUP_THRESHOLDS: [(usize, usize); 4] = [(200, 2), (600, 3), (1200, 4), (2400, 5)];

#[derive(Default)]
pub(super) struct BitWriter {
    buf: u32,
    live: u32,
}

impl BitWriter {
    pub(super) fn write(&mut self, output: &mut Vec<u8>, count: u32, value: u32) {
        while self.live >= 8 {
            output.push((self.buf >> 24) as u8);
            self.buf <<= 8;
            self.live -= 8;
        }
        self.buf |= value << (32 - self.live - count);
        self.live += count;
    }

    pub(super) fn write_bytes(&mut self, output: &mut Vec<u8>, bytes: &[u8]) {
        for &byte in bytes {
            self.write(output, 8, u32::from(byte));
        }
    }

    pub(super) fn write_u48(&mut self, output: &mut Vec<u8>, value: u64) {
        self.write(output, 24, (value >> 24) as u32);
        self.write(output, 24, (value & 0xFF_FFFF) as u32);
    }

    pub(super) fn finish(&mut self, output: &mut Vec<u8>) {
        while self.live > 0 {
            output.push((self.buf >> 24) as u8);
            self.buf <<= 8;
            self.live = self.live.saturating_sub(8);
        }
    }
}

fn prefix_sum(counts: &mut [u32]) {
    let mut sum = 0u32;
    for slot in counts {
        let c = *slot;
        *slot = sum;
        sum += c;
    }
}

#[derive(Default)]
pub(super) struct BwtScratch {
    pub(super) order: Vec<u32>,
    tmp: Vec<u32>,
    rank: Vec<u32>,
    next_rank: Vec<u32>,
    counts: Vec<u32>,
}

impl BwtScratch {
    pub(super) fn sort(&mut self, block: &[u8]) -> usize {
        let n = block.len();
        if self.order.len() < n {
            self.order.resize(n, 0);
            self.tmp.resize(n, 0);
            self.rank.resize(n, 0);
            self.next_rank.resize(n, 0);
            self.counts.resize(n, 0);
        }
        if n == 1 {
            self.order[0] = 0;
            return 0;
        }
        let mut bucket = [0u32; BYTE_VALUES];
        for &b in block {
            bucket[usize::from(b)] += 1;
        }
        prefix_sum(&mut bucket);
        for (i, &b) in block.iter().enumerate() {
            let slot = &mut bucket[usize::from(b)];
            self.order[*slot as usize] = i as u32;
            *slot += 1;
        }
        self.rank[self.order[0] as usize] = 0;
        let mut classes = 1usize;
        for i in 1..n {
            let (a, b) = (self.order[i - 1] as usize, self.order[i] as usize);
            classes += usize::from(block[a] != block[b]);
            self.rank[b] = (classes - 1) as u32;
        }
        let mut span = 1usize;
        while span < n && classes < n {
            for i in 0..n {
                let pos = self.order[i] as usize;
                self.tmp[i] = (if pos >= span {
                    pos - span
                } else {
                    pos + n - span
                }) as u32;
            }
            let counts = &mut self.counts[..classes];
            counts.fill(0);
            for &p in &self.tmp[..n] {
                counts[self.rank[p as usize] as usize] += 1;
            }
            prefix_sum(counts);
            for &p in &self.tmp[..n] {
                let slot = &mut counts[self.rank[p as usize] as usize];
                self.order[*slot as usize] = p;
                *slot += 1;
            }
            self.next_rank[self.order[0] as usize] = 0;
            classes = 1;
            let shift = |x: usize| if x + span < n { x + span } else { x + span - n };
            for i in 1..n {
                let (a, b) = (self.order[i - 1] as usize, self.order[i] as usize);
                if self.rank[a] != self.rank[b] || self.rank[shift(a)] != self.rank[shift(b)] {
                    classes += 1;
                }
                self.next_rank[b] = (classes - 1) as u32;
            }
            core::mem::swap(&mut self.rank, &mut self.next_rank);
            span *= 2;
        }
        self.order[..n].iter().position(|&p| p == 0).unwrap()
    }
}

#[derive(Default)]
pub(super) struct EncoderTables {
    symbols: Vec<u16>,
    selectors: Vec<u8>,
}

impl EncoderTables {
    pub(super) fn encode(
        &mut self,
        bytes: &[u8],
        order: &[u32],
        in_use: &[bool; BYTE_VALUES],
        writer: &mut BitWriter,
        output: &mut Vec<u8>,
    ) {
        let mut frequencies = [0i32; ALPHABET_SIZE_MAX];
        let symbols_in_use = self.generate_symbols(bytes, order, in_use, &mut frequencies);
        let alphabet_size = symbols_in_use + 2;
        let mut lengths = alloc::vec![[0u8; ALPHABET_SIZE_MAX]; GROUPS_MAX];
        let groups = self.choose_tables(alphabet_size, &frequencies, &mut lengths);
        let mut codes = alloc::vec![[0u32; ALPHABET_SIZE_MAX]; groups];
        for g in 0..groups {
            assign_codes(&mut codes[g], &lengths[g][..alphabet_size]);
        }
        write_mapping(in_use, writer, output);
        writer.write(output, 3, groups as u32);
        writer.write(output, 15, self.selectors.len() as u32);
        let mut recent: [u8; GROUPS_MAX] = core::array::from_fn(|i| i as u8);
        for &sel in &self.selectors {
            let idx = recent.iter().position(|&t| t == sel).unwrap();
            recent.copy_within(..idx, 1);
            recent[0] = sel;
            for _ in 0..idx {
                writer.write(output, 1, 1);
            }
            writer.write(output, 1, 0);
        }
        for table in &lengths[..groups] {
            let mut cur = table[0];
            writer.write(output, 5, u32::from(cur));
            for &len in &table[..alphabet_size] {
                while cur < len {
                    writer.write(output, 2, 2);
                    cur += 1;
                }
                while cur > len {
                    writer.write(output, 2, 3);
                    cur -= 1;
                }
                writer.write(output, 1, 0);
            }
        }
        for (chunk, &sel) in self.symbols.chunks(GROUP_SYMBOLS).zip(&self.selectors) {
            let (t_len, t_code) = (&lengths[usize::from(sel)], &codes[usize::from(sel)]);
            for &sym in chunk {
                let s = usize::from(sym);
                writer.write(output, u32::from(t_len[s]), t_code[s]);
            }
        }
    }

    fn generate_symbols(
        &mut self,
        bytes: &[u8],
        order: &[u32],
        in_use: &[bool; BYTE_VALUES],
        frequencies: &mut [i32; ALPHABET_SIZE_MAX],
    ) -> usize {
        let mut seq = [0u8; BYTE_VALUES];
        let mut used_count = 0;
        for (b, &used) in in_use.iter().enumerate() {
            if used {
                seq[b] = used_count as u8;
                used_count += 1;
            }
        }
        self.symbols.clear();
        let mut mtf: [u8; BYTE_VALUES] = core::array::from_fn(|i| i as u8);
        let n = bytes.len();
        let mut zeros = 0usize;
        for &pos in order {
            let pos = pos as usize;
            let val = seq[usize::from(bytes[if pos == 0 { n - 1 } else { pos - 1 }])];
            if mtf[0] == val {
                zeros += 1;
                continue;
            }
            while zeros > 0 {
                zeros -= 1;
                let s = usize::from(if zeros & 1 == 0 { RUN_A } else { RUN_B });
                self.symbols.push(s as u16);
                frequencies[s] += 1;
                zeros >>= 1;
            }
            let idx = mtf.iter().position(|&v| v == val).unwrap();
            mtf.copy_within(..idx, 1);
            mtf[0] = val;
            self.symbols.push((idx + 1) as u16);
            frequencies[idx + 1] += 1;
        }
        while zeros > 0 {
            zeros -= 1;
            let s = usize::from(if zeros & 1 == 0 { RUN_A } else { RUN_B });
            self.symbols.push(s as u16);
            frequencies[s] += 1;
            zeros >>= 1;
        }
        self.symbols.push((used_count + 1) as u16);
        frequencies[used_count + 1] += 1;
        used_count
    }

    fn choose_tables(
        &mut self,
        alphabet_size: usize,
        frequencies: &[i32; ALPHABET_SIZE_MAX],
        lengths: &mut [[u8; ALPHABET_SIZE_MAX]],
    ) -> usize {
        let groups = GROUP_THRESHOLDS
            .iter()
            .find(|&&(limit, _)| self.symbols.len() < limit)
            .map_or(GROUPS_MAX, |&(_, count)| count);
        let mut rem_freq = self.symbols.len() as i32;
        let mut start = 0usize;
        for parts in (1..=groups).rev() {
            let target = rem_freq / parts as i32;
            let (mut taken, mut freq) = (0, 0);
            while freq < target && start + taken < alphabet_size {
                freq += frequencies[start + taken];
                taken += 1;
            }
            if taken > 1 && parts != groups && parts != 1 && (groups - parts) % 2 == 1 {
                taken -= 1;
                freq -= frequencies[start + taken];
            }
            for (sym, len) in lengths[parts - 1][..alphabet_size].iter_mut().enumerate() {
                *len = if (start..start + taken).contains(&sym) {
                    0
                } else {
                    15
                };
            }
            start += taken;
            rem_freq -= freq;
        }
        let mut group_freqs = alloc::vec![[0i32; ALPHABET_SIZE_MAX]; groups];
        for _ in 0..4 {
            for freqs in &mut group_freqs {
                freqs[..alphabet_size].fill(0);
            }
            self.selectors.clear();
            for chunk in self.symbols.chunks(GROUP_SYMBOLS) {
                let best = (0..groups)
                    .min_by_key(|&g| {
                        chunk
                            .iter()
                            .map(|&s| u32::from(lengths[g][usize::from(s)]))
                            .sum::<u32>()
                    })
                    .unwrap();
                self.selectors.push(best as u8);
                for &s in chunk {
                    group_freqs[best][usize::from(s)] += 1;
                }
            }
            for g in 0..groups {
                make_code_lengths(
                    &mut lengths[g][..alphabet_size],
                    &group_freqs[g][..alphabet_size],
                );
            }
        }
        groups
    }
}

fn write_mapping(in_use: &[bool; BYTE_VALUES], writer: &mut BitWriter, output: &mut Vec<u8>) {
    let mut group_mask = 0u32;
    for g in 0..16 {
        if in_use[g * 16..(g + 1) * 16].iter().any(|&u| u) {
            group_mask |= 0x8000 >> g;
        }
    }
    writer.write(output, 16, group_mask);
    for g in 0..16 {
        if group_mask & (0x8000 >> g) != 0 {
            let mut mask = 0u32;
            for i in 0..16 {
                if in_use[g * 16 + i] {
                    mask |= 0x8000 >> i;
                }
            }
            writer.write(output, 16, mask);
        }
    }
}

fn make_code_lengths(lengths: &mut [u8], freqs: &[i32]) {
    let n = lengths.len();
    let mut weight = [0i32; NODE_SLOTS];
    let mut parent = [-1i32; NODE_SLOTS];
    for (s, &f) in freqs.iter().enumerate() {
        weight[s + 1] = f.max(1) << 8;
    }
    let mut heap = BinaryHeap::with_capacity(n);
    loop {
        let mut nodes = n;
        parent[1..=n].fill(-1);
        heap.clear();
        for s in 1..=n {
            heap.push(Reverse((weight[s], s)));
        }
        while heap.len() > 1 {
            let Reverse((w1, n1)) = heap.pop().unwrap();
            let Reverse((w2, n2)) = heap.pop().unwrap();
            nodes += 1;
            parent[n1] = nodes as i32;
            parent[n2] = nodes as i32;
            let w = ((w1 & !0xFF).wrapping_add(w2 & !0xFF)) | (1 + (w1 & 0xFF).max(w2 & 0xFF));
            weight[nodes] = w;
            parent[nodes] = -1;
            heap.push(Reverse((w, nodes)));
        }
        let mut too_long = false;
        for (s, len) in lengths.iter_mut().enumerate() {
            let (mut depth, mut node) = (0usize, s + 1);
            while parent[node] >= 0 {
                node = parent[node] as usize;
                depth += 1;
            }
            *len = depth as u8;
            too_long |= depth > CODE_LENGTH_ENCODE_MAX;
        }
        if !too_long {
            return;
        }
        for w in &mut weight[1..=n] {
            *w = (1 + (*w >> 8) / 2) << 8;
        }
    }
}

fn assign_codes(codes: &mut [u32], lengths: &[u8]) {
    let min_len = lengths.iter().copied().min().unwrap();
    let max_len = lengths.iter().copied().max().unwrap();
    let mut code = 0u32;
    for len in min_len..=max_len {
        for (sym, &l) in lengths.iter().enumerate() {
            if l == len {
                codes[sym] = code;
                code += 1;
            }
        }
        code <<= 1;
    }
}
