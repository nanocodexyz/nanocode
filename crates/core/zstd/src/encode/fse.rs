use crate::entropy::{bitstream::highbit32, fse::table_step};

pub(crate) const TABLE_LOG_MIN: u32 = 5;
pub(crate) const TABLE_LOG_MAX: u32 = 12;
const SYMBOLS_MAX: usize = 256;

pub(crate) struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    container: u64,
    count: u32,
}

impl<'a> BitWriter<'a> {
    pub(crate) const fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            container: 0,
            count: 0,
        }
    }

    #[inline]
    pub(crate) fn add(&mut self, value: u64, bits: u32) {
        if self.count + bits >= u64::BITS {
            self.flush();
        }
        self.container |= (value & ((1u64 << bits).wrapping_sub(1))) << self.count;
        self.count += bits;
    }

    #[inline]
    pub(crate) fn flush(&mut self) {
        let bytes = (self.count >> 3) as usize;
        self.out
            .extend_from_slice(&self.container.to_le_bytes()[..bytes]);
        self.container >>= (bytes as u32) << 3;
        self.count &= 7;
    }

    pub(crate) fn close(mut self) {
        self.add(1, 1);
        self.flush();
        if self.count > 0 {
            self.out.push(self.container as u8);
        }
    }
}

pub(crate) fn optimal_table_log(table_log_max: u32, total: usize, max_symbol: usize) -> u32 {
    let min_log = (highbit32(total as u32) + 1).min(highbit32(max_symbol as u32) + 2);
    let from_total = i64::from(highbit32((total - 1) as u32)) - 2;
    i64::from(table_log_max)
        .min(from_total)
        .max(i64::from(min_log))
        .clamp(i64::from(TABLE_LOG_MIN), i64::from(TABLE_LOG_MAX)) as u32
}

pub(crate) fn normalize(
    norm: &mut [i16],
    table_log: u32,
    counts: &[u32],
    total: usize,
    max_symbol: usize,
    low_probability: bool,
) {
    const UNASSIGNED: i16 = -2;
    let low_count: i16 = if low_probability { -1 } else { 1 };
    let mut total = total as u64;
    let mut distributed = 0u32;
    let low_threshold = total >> table_log;
    let mut low_one = (total * 3) >> (table_log + 1);
    for s in 0..=max_symbol {
        let c = u64::from(counts[s]);
        if c == 0 {
            norm[s] = 0;
        } else if c <= low_threshold {
            norm[s] = low_count;
            distributed += 1;
            total -= c;
        } else if c <= low_one {
            norm[s] = 1;
            distributed += 1;
            total -= c;
        } else {
            norm[s] = UNASSIGNED;
        }
    }
    let mut to_dist = (1u32 << table_log) - distributed;
    if to_dist == 0 {
        return;
    }
    if total / u64::from(to_dist) > low_one {
        low_one = (total * 3) / (u64::from(to_dist) * 2);
        for s in 0..=max_symbol {
            let c = u64::from(counts[s]);
            if norm[s] == UNASSIGNED && c <= low_one {
                norm[s] = 1;
                distributed += 1;
                total -= c;
            }
        }
        to_dist = (1u32 << table_log) - distributed;
    }
    if total == 0 {
        let most = (0..=max_symbol)
            .filter(|&s| norm[s] > 0)
            .max_by_key(|&s| (counts[s], std::cmp::Reverse(s)))
            .unwrap_or(0);
        norm[most] += to_dist as i16;
        return;
    }
    let step_log = 62 - u64::from(table_log);
    let middle = (1u64 << (step_log - 1)) - 1;
    let step = ((1u64 << step_log) * u64::from(to_dist) + middle) / total;
    let mut running = middle;
    for s in 0..=max_symbol {
        if norm[s] == UNASSIGNED {
            let end = running + u64::from(counts[s]) * step;
            norm[s] = ((end >> step_log) - (running >> step_log)) as i16;
            running = end;
        }
    }
}

pub(crate) fn write_description(
    out: &mut Vec<u8>,
    norm: &[i16],
    max_symbol: usize,
    table_log: u32,
) {
    let table_size = 1i32 << table_log;
    let (mut stream, mut count_bits) = (table_log - TABLE_LOG_MIN, 4i32);
    let (mut remaining, mut threshold, mut bits) =
        (table_size + 1, table_size, table_log as i32 + 1);
    let (mut sym, mut prev_zero, alphabet) = (0usize, false, max_symbol + 1);
    let flush = |out: &mut Vec<u8>, stream: &mut u32, cb: &mut i32| {
        if *cb > 16 {
            out.extend_from_slice(&(*stream as u16).to_le_bytes());
            *stream >>= 16;
            *cb -= 16;
        }
    };
    while sym < alphabet && remaining > 1 {
        if prev_zero {
            let mut start = sym;
            while sym < alphabet && norm[sym] == 0 {
                sym += 1;
            }
            while sym >= start + 24 {
                start += 24;
                stream += 0xFFFF << count_bits;
                out.extend_from_slice(&(stream as u16).to_le_bytes());
                stream >>= 16;
            }
            while sym >= start + 3 {
                start += 3;
                stream += 3 << count_bits;
                count_bits += 2;
            }
            stream += ((sym - start) as u32) << count_bits;
            count_bits += 2;
            flush(out, &mut stream, &mut count_bits);
        }
        let mut count = i32::from(norm[sym]);
        sym += 1;
        let max = (2 * threshold - 1) - remaining;
        remaining -= count.abs();
        count += 1;
        if count >= threshold {
            count += max;
        }
        stream += (count as u32) << count_bits;
        count_bits += bits - i32::from(count < max);
        prev_zero = count == 1;
        while remaining < threshold {
            bits -= 1;
            threshold >>= 1;
        }
        flush(out, &mut stream, &mut count_bits);
    }
    out.extend_from_slice(&stream.to_le_bytes()[..((count_bits + 7) / 8) as usize]);
}

#[derive(Clone, Copy, Default)]
struct Transform {
    delta_bits: u32,
    delta_state: i32,
}

pub(crate) struct CTable {
    table_log: u32,
    states: Vec<u16>,
    transforms: [Transform; SYMBOLS_MAX],
}

impl Default for CTable {
    fn default() -> Self {
        Self {
            table_log: 0,
            states: Vec::new(),
            transforms: [Transform::default(); SYMBOLS_MAX],
        }
    }
}

impl CTable {
    pub(crate) fn rle(&mut self, symbol: u8) {
        self.table_log = 0;
        self.states.clear();
        self.states.push(0);
        self.transforms[usize::from(symbol)] = Transform::default();
    }

    pub(crate) fn build(
        &mut self,
        norm: &[i16],
        max_symbol: usize,
        table_log: u32,
        spread: &mut Vec<u8>,
    ) {
        let table_size = 1usize << table_log;
        let (mask, step) = (table_size - 1, table_step(table_size));
        let mut cumulative = [0u32; SYMBOLS_MAX + 1];
        spread.clear();
        spread.resize(table_size, 0);
        let mut high = table_size - 1;
        for s in 0..=max_symbol {
            if norm[s] == -1 {
                cumulative[s + 1] = cumulative[s] + 1;
                spread[high] = s as u8;
                high = high.wrapping_sub(1);
            } else {
                cumulative[s + 1] = cumulative[s] + norm[s].max(0) as u32;
            }
        }
        let mut pos = 0;
        for s in 0..=max_symbol {
            for _ in 0..norm[s].max(0) {
                spread[pos] = s as u8;
                pos = (pos + step) & mask;
                while pos > high {
                    pos = (pos + step) & mask;
                }
            }
        }
        self.table_log = table_log;
        self.states.clear();
        self.states.resize(table_size, 0);
        for (cell, &s) in spread.iter().enumerate() {
            let next = &mut cumulative[usize::from(s)];
            self.states[*next as usize] = (table_size + cell) as u16;
            *next += 1;
        }
        let mut total = 0i32;
        for s in 0..=max_symbol {
            let t = &mut self.transforms[s];
            match norm[s] {
                0 => t.delta_bits = ((table_log + 1) << 16) - table_size as u32,
                -1 | 1 => {
                    t.delta_bits = (table_log << 16) - table_size as u32;
                    t.delta_state = total - 1;
                    total += 1;
                }
                n => {
                    let n = n as u32;
                    let bits_out = table_log - highbit32(n - 1);
                    t.delta_bits = (bits_out << 16) - (n << bits_out);
                    t.delta_state = total - n as i32;
                    total += n as i32;
                }
            }
        }
    }
}

pub(crate) struct CState(u32);

impl CState {
    #[inline]
    pub(crate) fn new(table: &CTable, symbol: u8) -> Self {
        let t = table.transforms[usize::from(symbol)];
        let bits_out = (t.delta_bits + (1 << 15)) >> 16;
        let value = (bits_out << 16).wrapping_sub(t.delta_bits);
        let idx = ((value >> bits_out) as i32 + t.delta_state) as usize;
        Self(u32::from(table.states[idx & (table.states.len() - 1)]))
    }

    #[inline]
    pub(crate) fn encode(&mut self, bits: &mut BitWriter<'_>, table: &CTable, symbol: u8) {
        let t = table.transforms[usize::from(symbol)];
        let bits_out = (self.0 + t.delta_bits) >> 16;
        bits.add(u64::from(self.0), bits_out);
        let idx = ((self.0 >> bits_out) as i32 + t.delta_state) as usize;
        self.0 = u32::from(table.states[idx & (table.states.len() - 1)]);
    }

    pub(crate) fn flush(&self, bits: &mut BitWriter<'_>, table: &CTable) {
        bits.add(u64::from(self.0), table.table_log);
    }
}

pub(crate) fn cost_bits(
    counts: &[u32],
    max_symbol: usize,
    norm: &[i16],
    table_log: u32,
) -> Option<f64> {
    let mut cost = 0.0;
    for s in 0..=max_symbol {
        if counts[s] != 0 {
            let p = match norm.get(s).copied() {
                None | Some(0) => return None,
                Some(n) => f64::from(n.max(1)),
            };
            cost += f64::from(counts[s]) * (f64::from(table_log) - p.log2()).max(0.0);
        }
    }
    Some(cost)
}
