use super::fse::{self, BitWriter, CState, CTable};

pub(crate) const SYMBOLS: usize = 256;
const WEIGHT_MAX: usize = 12;
const CODE_MASK: u16 = 0x7FF;
const LEN_SHIFT: u32 = 11;

pub(crate) struct Huffman {
    table: [u16; SYMBOLS],
    committed_table: [u16; SYMBOLS],
    committed: bool,
    pending_commit: bool,
}

impl Default for Huffman {
    fn default() -> Self {
        Self {
            table: [0; SYMBOLS],
            committed_table: [0; SYMBOLS],
            committed: false,
            pending_commit: false,
        }
    }
}

impl Huffman {
    pub(crate) const fn commit(&mut self) {
        if self.pending_commit {
            self.committed_table = self.table;
            self.committed = true;
            self.pending_commit = false;
        }
    }

    pub(crate) const fn mark_pending(&mut self, pending: bool) {
        self.pending_commit = pending;
    }

    pub(crate) fn committed_bits(&self, counts: &[u32; SYMBOLS], max_symbol: usize) -> Option<u64> {
        if !self.committed {
            return None;
        }
        let mut bits = 0u64;
        for (sym, &count) in counts[..=max_symbol].iter().enumerate() {
            if count > 0 {
                let len = u64::from(self.committed_table[sym] >> LEN_SHIFT);
                if len == 0 {
                    return None;
                }
                bits += u64::from(count) * len;
            }
        }
        Some(bits)
    }

    pub(crate) fn encode(&self, out: &mut Vec<u8>, symbols: &[u8], committed: bool) {
        let table = if committed {
            &self.committed_table
        } else {
            &self.table
        };
        out.reserve(symbols.len() + 16);
        let mut bits = BitWriter::new(out);
        for &sym in symbols.iter().rev() {
            let e = table[usize::from(sym)];
            bits.add(u64::from(e & CODE_MASK), u32::from(e >> LEN_SHIFT));
        }
        bits.close();
    }

    pub(crate) fn build_and_write(
        &mut self,
        counts: &[u32; SYMBOLS],
        max_symbol: usize,
        limit: u32,
        out: &mut Vec<u8>,
    ) -> bool {
        let mut lengths = [0u8; SYMBOLS];
        let mut nodes: Vec<(u64, usize)> = counts[..=max_symbol]
            .iter()
            .enumerate()
            .filter_map(|(s, &c)| (c > 0).then_some((u64::from(c), s)))
            .collect();
        let leaves = nodes.len();
        assert!(leaves >= 2);
        nodes.sort_unstable();
        let (mut parents, mut nw) = ([0usize; 2 * SYMBOLS], [0u64; 2 * SYMBOLS]);
        for (i, &(c, _)) in nodes.iter().enumerate() {
            nw[i] = c;
        }
        let (mut leaf, mut inner) = (0, leaves);
        for node in leaves..2 * leaves - 1 {
            let mut pick = || {
                if leaf < leaves && (inner >= node || nw[leaf] <= nw[inner]) {
                    leaf += 1;
                    leaf - 1
                } else {
                    inner += 1;
                    inner - 1
                }
            };
            let (a, b) = (pick(), pick());
            nw[node] = nw[a] + nw[b];
            parents[a] = node;
            parents[b] = node;
        }
        let mut depths = [0u8; 2 * SYMBOLS];
        for node in (0..2 * leaves - 2).rev() {
            depths[node] = depths[parents[node]].saturating_add(1);
        }
        for (i, &(_, sym)) in nodes.iter().enumerate() {
            lengths[sym] = depths[i];
        }
        let limit_len = limit as u8;
        if lengths.iter().any(|&l| l > limit_len) {
            let full = 1u64 << limit;
            let mut kraft = 0u64;
            for l in &mut lengths {
                *l = (*l).min(limit_len);
                if *l > 0 {
                    kraft += 1 << (limit - u32::from(*l));
                }
            }
            while kraft > full {
                let s = (0..SYMBOLS)
                    .filter(|&s| lengths[s] > 0 && lengths[s] < limit_len)
                    .max_by_key(|&s| (lengths[s], std::cmp::Reverse(counts[s])))
                    .unwrap();
                lengths[s] += 1;
                kraft -= 1 << (limit - u32::from(lengths[s]));
            }
            while kraft < full {
                let room = full - kraft;
                let s = (0..SYMBOLS)
                    .filter(|&s| {
                        lengths[s] > 1 && (1u64 << (limit - u32::from(lengths[s]))) <= room
                    })
                    .max_by_key(|&s| (counts[s], std::cmp::Reverse(s)))
                    .unwrap();
                kraft += 1 << (limit - u32::from(lengths[s]));
                lengths[s] -= 1;
            }
        }
        let max_bits = u32::from(*lengths.iter().max().unwrap_or(&0));
        let (mut per_len, mut next) = ([0u16; WEIGHT_MAX + 1], [0u16; WEIGHT_MAX + 1]);
        for &l in &lengths[..=max_symbol] {
            per_len[usize::from(l)] += 1;
        }
        let mut start = 0u16;
        for l in (1..=max_bits as usize).rev() {
            next[l] = start;
            start = (start + per_len[l]) >> 1;
        }
        self.table = [0; SYMBOLS];
        for s in 0..=max_symbol {
            let l = usize::from(lengths[s]);
            if l > 0 {
                self.table[s] = next[l] | ((l as u16) << LEN_SHIFT);
                next[l] += 1;
            }
        }
        let mut weights = [0u8; SYMBOLS];
        for s in 0..max_symbol {
            if lengths[s] > 0 {
                weights[s] = (max_bits + 1 - u32::from(lengths[s])) as u8;
            }
        }
        if let Some(compressed) = compress_weights(&weights[..max_symbol])
            && (max_symbol > 128 || compressed.len() < max_symbol.div_ceil(2))
        {
            out.push(compressed.len() as u8);
            out.extend_from_slice(&compressed);
            return true;
        }
        if max_symbol <= 128 {
            out.push((127 + max_symbol) as u8);
            for pair in weights[..max_symbol].chunks(2) {
                out.push((pair[0] << 4) | pair.get(1).copied().unwrap_or(0));
            }
            return true;
        }
        false
    }
}

fn compress_weights(weights: &[u8]) -> Option<Vec<u8>> {
    let count = weights.len();
    if count <= 2 {
        return None;
    }
    let mut hist = [0u32; WEIGHT_MAX + 1];
    for &w in weights {
        hist[usize::from(w)] += 1;
    }
    let max_sym = hist.iter().rposition(|&n| n > 0)?;
    let most = *hist.iter().max()?;
    if most as usize == count || most == 1 {
        return None;
    }
    let table_log = fse::optimal_table_log(6, count, max_sym);
    let mut norm = [0i16; WEIGHT_MAX + 1];
    fse::normalize(&mut norm, table_log, &hist, count, max_sym, false);
    let mut out = Vec::new();
    fse::write_description(&mut out, &norm, max_sym, table_log);
    let (mut table, mut spread) = (CTable::default(), Vec::new());
    table.build(&norm, max_sym, table_log, &mut spread);
    let mut bits = BitWriter::new(&mut out);
    let last = count - 1;
    let mut states = if last.is_multiple_of(2) {
        [
            CState::new(&table, weights[last]),
            CState::new(&table, weights[last - 1]),
        ]
    } else {
        [
            CState::new(&table, weights[last - 1]),
            CState::new(&table, weights[last]),
        ]
    };
    for i in (0..last - 1).rev() {
        states[i & 1].encode(&mut bits, &table, weights[i]);
    }
    states[1].flush(&mut bits, &table);
    states[0].flush(&mut bits, &table);
    bits.close();
    (out.len() <= 127).then_some(out)
}
